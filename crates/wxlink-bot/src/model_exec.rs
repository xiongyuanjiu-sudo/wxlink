//! 可在配置热重载时热替换底层 `LlmRunner` 的模型执行器包装（engine 与独立 bot 共用）。
//!
//! `BotSupervisor` 在启动时只持有一个 `Arc<dyn ModelExecutor>`；如果直接把某一个 `Arc<LlmRunner>`
//! 固定交给它，热重载改了 `base_url`/`api_key`/`model` 或保存新 key 后，模型调用还在用旧的客户端。
//! 这个包装把「当前生效的主 `Arc<LlmRunner>` + 备选 `LlmRunner` 链 + 构建失败原因」放进短锁里：
//! 执行时克隆 Arc 后立刻释放锁再发 HTTP，配置热重载换入新 runner 毫秒级完成。
//!
//! # 多模型故障转移（参考 LangBot / AstrBot 的模型回退链）
//!
//! - 主模型与每个备选模型各自持有独立的 `LlmRunner`，因此各自有独立的 429 冷却与 auth 熔断状态：
//!   主模型被限流冷却 60 秒时，备选模型不会被同一个冷却窗口挡住。
//! - **取消绝不转移**：`cancel` 置位或错误为 `Cancelled` 时立即返回，绝不因「换备用模型再试一次」
//!   违背用户停止或 `/new` 取消的意图。
//! - **共享配额**：所有备选 runner 都使用主 `[llm].quota` 构造，切到备选不会绕过账单/次数上限。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use wxlink_ai::model::{CancelFlag, CompletionRequest, CompletionResponse};
use wxlink_assistant::llm_bridge::{
    build_fallback_runner, build_llm_runner, FallbackModel, LlmSettings,
};
use wxlink_assistant::llm_runner::{FailureKind, LlmMetrics, LlmRunner};
use wxlink_assistant::session::SessionFailure;

use crate::supervisor::ModelExecutor;

/// 真正烘进 `Client` / `LlmRunner` 的构造参数指纹：用原始字段逐一相等比较而不做哈希，避免哈希碰撞误判。
/// 请求层每次组装时读取的 `temperature`/`max_tokens`/`system_prompt`/`persona_extra` 等不放入，
/// 保存这类配置时保留原 runner，从而保住 401 熔断、429 冷却窗口与 `llm_metrics` 统计。
#[derive(Clone, PartialEq, Debug)]
struct RunnerFingerprint {
    base_url: String,
    api_key: String,
    model: String,
    timeout_secs: u64,
    quota_enabled: bool,
    quota_calls_per_hour: Option<u32>,
    quota_calls_per_day: Option<u32>,
    quota_daily_cost: Option<f64>,
    price_input: Option<f64>,
    price_cache_hit: Option<f64>,
    price_output: Option<f64>,
    billing_mode: Option<String>,
    // top_p / presence_penalty 数值不进 runner，但构建期 validate_sampling_and_fallbacks 会校验其合法性，
    // 因此只记录合法性：正常调整采样参数不重建 runner，非法值导致构建失败的变化仍能触发重建。
    top_p_invalid: bool,
    presence_penalty_invalid: bool,
    // 备选链构建读取 fb 的全部 8 个字段（含校验字段），直接存 Vec<FallbackModel> 原始字段。
    fallback_models: Vec<FallbackModel>,
}

impl RunnerFingerprint {
    fn from_settings(s: &LlmSettings) -> Self {
        let top_p_invalid = s
            .top_p
            .is_some_and(|v| !v.is_finite() || !(0.0..=1.0).contains(&v));
        let presence_penalty_invalid = s
            .presence_penalty
            .is_some_and(|v| !v.is_finite() || !(-2.0..=2.0).contains(&v));
        Self {
            base_url: s.base_url.clone(),
            api_key: s.api_key.clone(),
            model: s.model.clone(),
            timeout_secs: s.timeout_secs,
            quota_enabled: s.quota.enabled,
            quota_calls_per_hour: s.quota.calls_per_hour,
            quota_calls_per_day: s.quota.calls_per_day,
            quota_daily_cost: s.quota.daily_cost,
            price_input: s.price_input,
            price_cache_hit: s.price_cache_hit,
            price_output: s.price_output,
            billing_mode: s.billing_mode.clone(),
            top_p_invalid,
            presence_penalty_invalid,
            fallback_models: s.fallback_models.clone(),
        }
    }
}

struct Inner {
    runner: Option<Arc<LlmRunner>>,
    /// `(模型名, runner)`：调用该备选时必须把 `req.model` 覆写为该模型名，
    /// 否则 `CompletionRequest.model` 非空会盖掉 Client 默认模型名，变成「换端点没换模型」。
    fallbacks: Vec<(String, Arc<LlmRunner>)>,
    disabled_reason: Option<String>,
    /// 上次由 `update_from_llm` 应用的指纹；外层 `None` 表示初始 runner 由构造器直接塞入、尚未经该方法同步，
    /// 内层 `None` 表示上次应用的是未启用（`None` 或 `enabled=false`）配置。
    applied_fingerprint: Option<Option<RunnerFingerprint>>,
}

pub struct SwappableModelExecutor {
    inner: RwLock<Inner>,
    failover_count: AtomicU64,
    last_failover: Mutex<Option<String>>,
    last_latency_ms: AtomicU64,
}

impl SwappableModelExecutor {
    pub fn new(initial: Option<Arc<LlmRunner>>, disabled_reason: Option<String>) -> Self {
        Self {
            inner: RwLock::new(Inner {
                runner: initial,
                fallbacks: Vec::new(),
                disabled_reason,
                applied_fingerprint: None,
            }),
            failover_count: AtomicU64::new(0),
            last_failover: Mutex::new(None),
            last_latency_ms: AtomicU64::new(0),
        }
    }

    /// 按最新 `[llm]` 配置重建主 `LlmRunner` 与备选链（不发网络请求）；返回主模型是否启用成功。
    /// 配置 `enabled=false` 或 `None` 时清空 runner 但不报「错误」（`disabled_reason` 为 None）。
    /// 单个备选构建失败只记警告并跳过该备选，不连坐主模型。
    pub fn update_from_llm(&self, llm: Option<&LlmSettings>) -> bool {
        let fingerprint = llm
            .filter(|s| s.enabled)
            .map(RunnerFingerprint::from_settings);
        {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            // 指纹未变（含 None 与 enabled=false 对 None 幂等）只读校验后立即返回：不取写锁、不重建、不改 inner。
            if guard
                .applied_fingerprint
                .as_ref()
                .is_some_and(|applied| applied == &fingerprint)
            {
                return guard.runner.is_some();
            }
        }

        let mut next = match llm.filter(|s| s.enabled) {
            None => Inner {
                runner: None,
                fallbacks: Vec::new(),
                disabled_reason: None,
                applied_fingerprint: None,
            },
            Some(s) => {
                let (runner, disabled_reason) = match build_llm_runner(s) {
                    Ok(r) => (Some(r), None),
                    Err(e) => (None, Some(e)),
                };
                let mut fallbacks = Vec::new();
                for fb in &s.fallback_models {
                    match build_fallback_runner(s, fb) {
                        Ok(r) => fallbacks.push((fb.model.trim().to_string(), r)),
                        Err(e) => {
                            tracing::warn!(
                                model = %fb.model,
                                "备选模型构建失败，已跳过该备选：{e}"
                            );
                        }
                    }
                }
                Inner {
                    runner,
                    fallbacks,
                    disabled_reason,
                    applied_fingerprint: None,
                }
            }
        };
        next.applied_fingerprint = Some(fingerprint);
        let primary_ok = next.runner.is_some();
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        *guard = next;
        primary_ok
    }

    pub fn reset_circuit(&self) {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = &guard.runner {
            r.reset_circuit();
        }
        for (_, r) in &guard.fallbacks {
            r.reset_circuit();
        }
    }

    pub fn stats(&self) -> Option<(u64, u64)> {
        let m = self.runtime_metrics();
        m.map(|m| (m.chat_calls, m.judge_calls))
    }

    /// 主 + 备选汇总的运行指标（供 `bot_status.llm_metrics` 使用）。
    pub fn runtime_metrics(&self) -> Option<LlmMetrics> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if guard.runner.is_none() && guard.fallbacks.is_empty() {
            return None;
        }
        let mut out = LlmMetrics {
            last_latency_ms: self.last_latency_ms.load(Ordering::Relaxed),
            failover_count: self.failover_count.load(Ordering::Relaxed),
            last_failover: self
                .last_failover
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            fallback_models: guard.fallbacks.iter().map(|(m, _)| m.clone()).collect(),
            ..Default::default()
        };
        let mut runners: Vec<&LlmRunner> = Vec::new();
        if let Some(r) = &guard.runner {
            runners.push(r.as_ref());
        }
        for (_, r) in &guard.fallbacks {
            runners.push(r.as_ref());
        }
        for r in runners {
            let s = r.stats();
            out.chat_calls += s.chat_calls;
            out.judge_calls += s.judge_calls;
            out.failures += s.failures;
            out.prompt_tokens += s.prompt_tokens;
            out.completion_tokens += s.completion_tokens;
            out.cache_hit_tokens += s.cache_hit_tokens;
        }
        Some(out)
    }

    fn current_all(&self) -> Vec<(String, Option<String>, Arc<LlmRunner>)> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(1 + guard.fallbacks.len());
        if let Some(r) = &guard.runner {
            out.push(("主模型".to_string(), None, Arc::clone(r)));
        }
        for (model, r) in &guard.fallbacks {
            out.push((
                format!("备选模型 {model}"),
                Some(model.clone()),
                Arc::clone(r),
            ));
        }
        out
    }

    fn unavailable_error(&self, cancel: &CancelFlag) -> SessionFailure {
        if cancel.is_cancelled() {
            return SessionFailure::new("cancelled", "模型调用已取消");
        }
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        SessionFailure::new(
            "disabled",
            guard
                .disabled_reason
                .clone()
                .unwrap_or_else(|| "LLM 未启用（未配置或未打开 enabled 开关）".into()),
        )
    }

    fn run_with_failover(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
        is_judge: bool,
    ) -> Result<CompletionResponse, SessionFailure> {
        let chain = self.current_all();
        if chain.is_empty() {
            return Err(self.unavailable_error(&cancel));
        }

        let mut tried_desc: Vec<String> = Vec::new();
        let mut last_err: Option<SessionFailure> = None;
        // 整条主备链复用同一份请求：current_all 保证 override_model 为 None 的主模型恒在链首，
        // 轮到主模型时 req.model 尚未被备选改写；后续备选仅就地覆写模型名并借用引用。
        let mut req = req;

        for (label, override_model, runner) in chain {
            if cancel.is_cancelled() {
                return Err(SessionFailure::new("cancelled", "模型调用已取消"));
            }
            if let Some(m) = &override_model {
                req.model.clone_from(m);
            }
            let res = if is_judge {
                runner.complete_judge_ref(&req, cancel.clone())
            } else {
                runner.complete_chat_ref(&req, cancel.clone())
            };
            match res {
                Ok(resp) => {
                    self.last_latency_ms
                        .store(resp.elapsed_ms, Ordering::Relaxed);
                    if tried_desc.is_empty() {
                        // 主路径直接成功：清掉过期的「上次切换」提示，避免界面一直挂着旧主备切换文案。
                        if let Ok(mut g) = self.last_failover.lock() {
                            *g = None;
                        }
                    } else {
                        let note = format!("{} → {} 接管成功", tried_desc.join(" → "), label);
                        self.failover_count.fetch_add(1, Ordering::Relaxed);
                        if let Ok(mut g) = self.last_failover.lock() {
                            *g = Some(note);
                        }
                    }
                    return Ok(resp);
                }
                Err(e) => {
                    // 用户主动取消（含停机、`/new` 取消）绝不切换备选模型重试
                    if cancel.is_cancelled() || e.kind == FailureKind::Cancelled {
                        return Err(SessionFailure::new("cancelled", e.message));
                    }
                    tried_desc.push(format!("{label}({})", e.kind.code()));
                    last_err = Some(SessionFailure::new(e.kind.code(), e.message));
                }
            }
        }

        let last = last_err.unwrap_or_else(|| SessionFailure::new("network", "所有模型通道均失败"));
        Err(SessionFailure::new(
            last.kind,
            format!(
                "{}（模型链路均未成功：{}）",
                last.message,
                tried_desc.join(" → ")
            ),
        ))
    }
}

impl ModelExecutor for SwappableModelExecutor {
    fn execute_chat(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, SessionFailure> {
        self.run_with_failover(req, cancel, false)
    }

    fn execute_judge(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, SessionFailure> {
        self.run_with_failover(req, cancel, true)
    }

    fn circuit_reason(&self) -> Option<String> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        // 如果主 runner 鉴权熔断，但仍有未熔断的备选通道在服务，就不弹「LLM 已坏」横幅误导用户。
        let fallback_alive = guard
            .fallbacks
            .iter()
            .any(|(_, r)| r.circuit_reason().is_none());
        if let Some(r) = &guard.runner {
            if let Some(reason) = r.circuit_reason() {
                return if fallback_alive { None } else { Some(reason) };
            }
        }
        if guard.runner.is_none() && fallback_alive {
            return None;
        }
        guard.disabled_reason.clone()
    }

    fn runtime_metrics(&self) -> Option<LlmMetrics> {
        SwappableModelExecutor::runtime_metrics(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    use wxlink_ai::model::{ChatModel, LlmError, TokenUsage};
    use wxlink_assistant::llm_runner::LlmRunner;

    fn sample_request() -> CompletionRequest {
        CompletionRequest {
            model: "m".into(),
            messages: vec![
                wxlink_ai::llm::ChatMessage::system("s"),
                wxlink_ai::llm::ChatMessage::user("hi"),
            ],
            max_tokens: 32,
            temperature: None,
            stream: true,
            json_mode: false,
            include_usage: true,
            strip_images_on_reject: false,
            tools: Vec::new(),
            tool_choice: None,
            strip_tools_on_reject: false,
            top_p: None,
            presence_penalty: None,
            timeout_total: Duration::from_secs(2),
        }
    }

    /// 脚本化内存假模型：不走任何 HTTP，按队列依次返回预设结果，并记录每次收到的 `req.model`。
    struct ScriptedModel {
        script: StdMutex<VecDeque<Result<CompletionResponse, LlmError>>>,
        seen_models: Arc<StdMutex<Vec<String>>>,
    }

    impl ChatModel for ScriptedModel {
        fn complete(
            &self,
            req: &CompletionRequest,
            cancel: CancelFlag,
        ) -> Result<CompletionResponse, LlmError> {
            if cancel.is_cancelled() {
                return Err(LlmError::Cancelled);
            }
            self.seen_models
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(req.model.clone());
            self.script
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front()
                .unwrap_or(Err(LlmError::Timeout))
        }
    }

    fn ok_resp(text: &str, prompt: u64, completion: u64) -> CompletionResponse {
        CompletionResponse {
            text: text.into(),
            finish_reason: Some("stop".into()),
            tool_calls: Vec::new(),
            usage: Some(TokenUsage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                cache_hit_tokens: Some(prompt / 2),
                cache_miss_tokens: None,
            }),
            elapsed_ms: 120,
            chunks: 2,
        }
    }

    fn isolated_runner(
        model: Arc<dyn ChatModel>,
        dir: &std::path::Path,
        tag: &str,
    ) -> Arc<LlmRunner> {
        // 通过 LlmSettings 解析取得 QuotaConfig（wxlink-bot 不直接依赖 wxlink-state crate）；
        // 配额文件用独立路径隔离，测试内关闭配额上限避免触发文件计数。
        let s: LlmSettings = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "base_url": "http://127.0.0.1:9/v1",
            "api_key": "synthetic-test-key",
            "model": "m",
            "system_prompt": "",
            "quota": { "enabled": false }
        }))
        .unwrap();
        Arc::new(
            LlmRunner::new(model, s.quota)
                .with_quota_state_path(dir.join(format!("{tag}-quota.json"))),
        )
    }

    #[test]
    fn failover_skips_broken_primary_and_overrides_model_name_and_never_on_cancel() {
        let tmp = std::env::temp_dir().join(format!("wxlink-failover-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);

        let primary_seen = Arc::new(StdMutex::new(Vec::new()));
        let fb_seen = Arc::new(StdMutex::new(Vec::new()));
        let primary_model = Arc::new(ScriptedModel {
            script: StdMutex::new(VecDeque::from(vec![Err(LlmError::RateLimited {
                retry_after: Some(Duration::from_secs(30)),
            })])),
            seen_models: Arc::clone(&primary_seen),
        });
        let fb_model = Arc::new(ScriptedModel {
            script: StdMutex::new(VecDeque::from(vec![Ok(ok_resp("备用答上了", 100, 20))])),
            seen_models: Arc::clone(&fb_seen),
        });

        let exec = SwappableModelExecutor::new(None, None);
        {
            let mut g = exec.inner.write().unwrap_or_else(|e| e.into_inner());
            g.runner = Some(isolated_runner(primary_model, &tmp, "pri"));
            g.fallbacks = vec![(
                "fallback-model-b".to_string(),
                isolated_runner(fb_model, &tmp, "fb"),
            )];
        }

        // 1) 主模型 429（Retry-After 30s 不死等）→ 自动切到备选并覆写 req.model
        let resp = exec
            .execute_chat(sample_request(), CancelFlag::new())
            .expect("主 429 后备用应接管成功");
        assert_eq!(resp.text, "备用答上了");
        assert_eq!(
            fb_seen.lock().unwrap_or_else(|e| e.into_inner()).as_slice(),
            &["fallback-model-b".to_string()]
        );
        let m = exec.runtime_metrics().unwrap();
        assert_eq!(m.failover_count, 1);
        assert_eq!(m.prompt_tokens, 100);
        assert_eq!(m.completion_tokens, 20);
        assert_eq!(m.cache_hit_tokens, 50);
        assert!(m
            .last_failover
            .as_deref()
            .unwrap_or("")
            .contains("fallback-model-b"));

        // 2) 取消的请求绝不触发任何 HTTP 或备用切换
        let cancel = CancelFlag::new();
        cancel.cancel();
        let err = exec
            .execute_chat(sample_request(), cancel)
            .expect_err("已取消请求必须返回 cancelled");
        assert_eq!(err.kind, "cancelled");
        assert_eq!(
            exec.runtime_metrics().unwrap().failover_count,
            1,
            "取消请求不得计入故障转移次数"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn hot_swap_none_to_ready_and_disabled_reason_visibility() {
        let exec = SwappableModelExecutor::new(None, Some("环境变量 FOO_LLM_KEY 未设置".into()));
        assert_eq!(
            exec.circuit_reason().as_deref(),
            Some("环境变量 FOO_LLM_KEY 未设置")
        );
        let err = exec
            .execute_chat(sample_request(), CancelFlag::new())
            .expect_err("未配置 runner 时返回错误而不 panic");
        assert_eq!(err.kind, "disabled");
        assert!(err.message.contains("FOO_LLM_KEY"));

        // 热重载为合法配置（仅构造客户端，不访问网络）→ runner 就位，disabled_reason 清空。
        let llm: LlmSettings = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "base_url": "https://example.invalid/v1",
            "api_key": "synthetic-key",
            "model": "test-model",
            "system_prompt": "",
            "fallback_models": [
                { "model": "fallback-1" },
                { "model": "fallback-2", "base_url": "https://backup.invalid/v1", "api_key": "sk-2" }
            ]
        }))
        .unwrap();
        assert!(exec.update_from_llm(Some(&llm)));
        assert!(exec.circuit_reason().is_none());
        assert!(exec.stats().is_some());
        let m = exec.runtime_metrics().unwrap();
        assert_eq!(m.fallback_models, vec!["fallback-1", "fallback-2"]);

        // 换成引用不存在环境变量的配置 → 构建失败进入 disabled_reason 而非沿用旧 runner 偷跑旧 key。
        let bad: LlmSettings = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "base_url": "https://example.invalid/v1",
            "api_key": "${WXLINK_TEST_DEFINITELY_MISSING_ENV_98765}",
            "system_prompt": ""
        }))
        .unwrap();
        assert!(!exec.update_from_llm(Some(&bad)));
        assert_eq!(
            exec.circuit_reason()
                .map(|s| s.contains("WXLINK_TEST_DEFINITELY_MISSING_ENV_98765")),
            Some(true)
        );
        let err2 = exec
            .execute_chat(sample_request(), CancelFlag::new())
            .expect_err("配置失效后旧 runner 不得继续服役");
        assert_eq!(err2.kind, "disabled");

        // 显式关闭 enabled → runner 清空且不把 disabled 报错当成配置错误。
        assert!(!exec.update_from_llm(None));
        assert!(exec.circuit_reason().is_none());
        assert!(exec.runtime_metrics().is_none());
    }

    #[test]
    fn subscription_primary_bills_zero_and_metered_fallback_bills_after_failover() {
        use wxlink_assistant::llm_runner::{RunnerBilling, RunnerBillingMode};

        let tmp = std::env::temp_dir().join(format!(
            "wxlink-sub-billing-failover-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        // 主包月订阅模型：即便配了非零单价且用量很大，现金账单也记 0；遇到平台 429 仍走故障转移
        let primary_seen = Arc::new(StdMutex::new(Vec::new()));
        let primary_model = Arc::new(ScriptedModel {
            script: StdMutex::new(VecDeque::from(vec![
                Ok(ok_resp("包月主模型答", 2_000_000, 40)),
                Err(LlmError::RateLimited {
                    retry_after: Some(Duration::from_secs(30)),
                }),
            ])),
            seen_models: Arc::clone(&primary_seen),
        });
        let qs: LlmSettings = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "base_url": "http://127.0.0.1:9/v1",
            "api_key": "k",
            "model": "sub-model",
            "system_prompt": "",
            "quota": { "enabled": true, "daily_cost": 100.0 }
        }))
        .unwrap();

        let pri_quota_path = tmp.join("pri-quota.json");
        let pri_price = wxlink_assistant::ModelPrice {
            input_per_million: 2.0,
            cache_hit_per_million: 0.2,
            output_per_million: 3.0,
        };
        let pri_billing = RunnerBilling::for_model(
            "sub-model",
            Some(pri_price),
            RunnerBillingMode::Subscription,
        );
        let pri_runner = Arc::new(
            LlmRunner::new(primary_model, qs.quota.clone())
                .with_quota_state_path(pri_quota_path.clone())
                .with_billing(pri_billing),
        );

        let fb_seen = Arc::new(StdMutex::new(Vec::new()));
        let fb_model = Arc::new(ScriptedModel {
            script: StdMutex::new(VecDeque::from(vec![Ok(ok_resp("备用接管成功", 1000, 100))])),
            seen_models: Arc::clone(&fb_seen),
        });
        let fb_quota_path = tmp.join("fb-quota.json");
        let fb_runner = Arc::new(
            LlmRunner::new(fb_model, qs.quota).with_quota_state_path(fb_quota_path.clone()),
        );

        let exec = SwappableModelExecutor::new(None, None);
        {
            let mut g = exec.inner.write().unwrap_or_else(|e| e.into_inner());
            g.runner = Some(pri_runner);
            g.fallbacks = vec![("fb-metered-model".to_string(), fb_runner)];
        }

        let r1 = exec
            .execute_chat(sample_request(), CancelFlag::new())
            .unwrap();
        assert_eq!(r1.text, "包月主模型答");
        assert_eq!(exec.runtime_metrics().unwrap().failover_count, 0);

        let r2 = exec
            .execute_chat(sample_request(), CancelFlag::new())
            .unwrap();
        assert_eq!(r2.text, "备用接管成功");
        assert_eq!(primary_seen.lock().unwrap().len(), 2);
        assert_eq!(
            fb_seen.lock().unwrap().as_slice(),
            &["fb-metered-model".to_string()]
        );
        assert_eq!(exec.runtime_metrics().unwrap().failover_count, 1);

        let pri_q: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&pri_quota_path).unwrap()).unwrap();
        assert_eq!(
            pri_q["cost_today"], 0.0,
            "包月订阅模式现金 token 账单必须为 0"
        );
        assert_eq!(pri_q["calls_today"], 1);
        let fb_q: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&fb_quota_path).unwrap()).unwrap();
        assert!(
            fb_q["cost_today"].as_f64().unwrap_or(0.0) > 0.0,
            "按量备选必须记现金费用: {fb_q}"
        );
        assert!(fb_q["by_model"].get("fb-metered-model").is_some());
        assert!(fb_q["by_model"].get("sub-model").is_none());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn unique_test_tmp_dir(tag: &str) -> std::path::PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "wxlink-model-exec-{tag}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn runner_test_settings() -> LlmSettings {
        serde_json::from_value(serde_json::json!({
            "enabled": true,
            "base_url": "http://127.0.0.1:9/v1",
            "api_key": "key-a",
            "model": "main-model-a",
            "system_prompt": "",
            "temperature": 0.3,
            "quota": { "enabled": false }
        }))
        .unwrap()
    }

    #[test]
    fn update_from_llm_prompt_or_sampling_change_keeps_429_cooldown_and_metrics() {
        let tmp = unique_test_tmp_dir("keep-429");
        let llm = runner_test_settings();
        let exec = SwappableModelExecutor::new(None, None);
        assert!(exec.update_from_llm(Some(&llm)));

        let seen = Arc::new(StdMutex::new(Vec::new()));
        let primary_model = Arc::new(ScriptedModel {
            script: StdMutex::new(VecDeque::from(vec![
                Ok(ok_resp("先答上一次", 40, 6)),
                Err(LlmError::RateLimited {
                    retry_after: Some(Duration::from_secs(30)),
                }),
            ])),
            seen_models: Arc::clone(&seen),
        });
        let fake_runner = isolated_runner(primary_model, &tmp, "pri-429");
        exec.inner.write().unwrap_or_else(|e| e.into_inner()).runner =
            Some(Arc::clone(&fake_runner));

        exec.execute_chat(sample_request(), CancelFlag::new())
            .expect("首次调用成功");
        let e429 = exec
            .execute_chat(sample_request(), CancelFlag::new())
            .expect_err("第二次应触发 429");
        assert_eq!(e429.kind, "rate_limit");
        assert_eq!(seen.lock().unwrap_or_else(|e| e.into_inner()).len(), 2);

        // 只改请求层字段：runner 构造指纹不变，必须保留原 runner、429 冷却与已累加指标。
        let mut changed = llm.clone();
        changed.temperature = 0.95;
        changed.system_prompt = "新的人设".into();
        changed.max_tokens = 1024;
        changed.persona_extra = "追加偏好".into();
        assert!(exec.update_from_llm(Some(&changed)));

        let still = exec
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .runner
            .clone()
            .unwrap();
        assert!(
            Arc::ptr_eq(&still, &fake_runner),
            "请求层参数变化不得重建 runner"
        );
        let st = fake_runner.stats();
        assert_eq!(st.chat_calls, 1);
        assert_eq!(st.prompt_tokens, 40);
        assert_eq!(st.completion_tokens, 6);

        let cool_err = fake_runner
            .complete_judge(sample_request(), CancelFlag::new())
            .unwrap_err();
        assert_eq!(cool_err.kind, FailureKind::RateLimit);
        assert!(cool_err.retry_after_secs.is_some());
        assert!(cool_err.message.contains("冷却中"), "{}", cool_err.message);
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).len(),
            2,
            "冷却窗口内拒绝应发生在 HTTP 前，不再调用底层模型"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn update_from_llm_prompt_change_keeps_401_auth_circuit() {
        let tmp = unique_test_tmp_dir("keep-401");
        let llm = runner_test_settings();
        let exec = SwappableModelExecutor::new(None, None);
        assert!(exec.update_from_llm(Some(&llm)));

        let auth_model = Arc::new(ScriptedModel {
            script: StdMutex::new(VecDeque::from(vec![Err(LlmError::Auth)])),
            seen_models: Arc::new(StdMutex::new(Vec::new())),
        });
        let auth_runner = isolated_runner(auth_model, &tmp, "pri-401");
        exec.inner.write().unwrap_or_else(|e| e.into_inner()).runner =
            Some(Arc::clone(&auth_runner));

        let auth_err = exec
            .execute_chat(sample_request(), CancelFlag::new())
            .expect_err("401 应触发鉴权熔断");
        assert_eq!(auth_err.kind, "auth");
        assert!(auth_runner.circuit_reason().is_some());

        let mut changed = llm.clone();
        changed.system_prompt = "只改 system_prompt".into();
        assert!(exec.update_from_llm(Some(&changed)));

        let still = exec
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .runner
            .clone()
            .unwrap();
        assert!(Arc::ptr_eq(&still, &auth_runner));
        assert!(
            still.circuit_reason().is_some(),
            "保存人设等非连接配置不得误清 401 熔断状态"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn update_from_llm_rebuilds_when_key_url_or_model_changes() {
        let llm = runner_test_settings();
        let exec = SwappableModelExecutor::new(None, None);
        assert!(exec.update_from_llm(Some(&llm)));

        // 先放入一个已 401 熔断的 runner，验证换 key/url/model 后确实换成新实例且熔断清空。
        let tmp = unique_test_tmp_dir("rebuild-circuit");
        let auth_runner = isolated_runner(
            Arc::new(ScriptedModel {
                script: StdMutex::new(VecDeque::from(vec![Err(LlmError::Auth)])),
                seen_models: Arc::new(StdMutex::new(Vec::new())),
            }),
            &tmp,
            "rebuild-auth",
        );
        // 用假模型触发 401 熔断（不访问网络），模拟线上已熔断的 runner。
        exec.inner.write().unwrap_or_else(|e| e.into_inner()).runner =
            Some(Arc::clone(&auth_runner));
        let _ = auth_runner.complete_chat(sample_request(), CancelFlag::new());
        assert!(auth_runner.circuit_reason().is_some());

        let prev_arc = auth_runner;
        let mut change_key = llm;
        change_key.api_key = "key-b".into();
        assert!(exec.update_from_llm(Some(&change_key)));
        let after_key = exec
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .runner
            .clone()
            .unwrap();
        assert!(
            !Arc::ptr_eq(&prev_arc, &after_key),
            "改 api_key 必须重建 runner"
        );
        assert!(after_key.circuit_reason().is_none());

        let mut change_url = change_key;
        change_url.base_url = "https://other.invalid/v1".into();
        assert!(exec.update_from_llm(Some(&change_url)));
        let after_url = exec
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .runner
            .clone()
            .unwrap();
        assert!(
            !Arc::ptr_eq(&after_key, &after_url),
            "改 base_url 必须重建 runner"
        );

        let mut change_model = change_url;
        change_model.model = "main-model-b".into();
        assert!(exec.update_from_llm(Some(&change_model)));
        let after_model = exec
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .runner
            .clone()
            .unwrap();
        assert!(
            !Arc::ptr_eq(&after_url, &after_model),
            "改 model 必须重建 runner"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn update_from_llm_repeated_identical_config_is_idempotent() {
        let exec = SwappableModelExecutor::new(None, Some("初始环境变量未设置".into()));
        // 首次同步 None 要把构造器携带的 disabled_reason 清掉；之后再传 None 保持幂等。
        assert!(!exec.update_from_llm(None));
        assert!(exec.circuit_reason().is_none());

        let llm = runner_test_settings();
        assert!(exec.update_from_llm(Some(&llm)));
        let r1 = exec
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .runner
            .clone()
            .unwrap();
        assert!(exec.update_from_llm(Some(&llm)));
        let r2 = exec
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .runner
            .clone()
            .unwrap();
        assert!(Arc::ptr_eq(&r1, &r2), "相同配置重复保存不得重建 runner");

        let mut disabled = llm;
        disabled.enabled = false;
        assert!(!exec.update_from_llm(Some(&disabled)));
        assert!(!exec.update_from_llm(None));
        assert!(exec.runtime_metrics().is_none());
        assert!(exec.circuit_reason().is_none());
    }
}
