//! 模型费用台账汇总快照 + 端点模型目录/余额富化查询（engine 与独立 bot 共用）。

use std::path::Path;

use serde_json::{json, Value};
use wxlink_ai::model::CancelFlag;
use wxlink_state::pricing::{builtin_price, resolve_price, PriceOverride};
use wxlink_state::quota::{self, QuotaConfig, QuotaState};

/// 按模型名启发式判断是否可能是视觉模型（只用于拉取模型列表时的界面标签提示，不用于强制门禁）。
pub fn looks_like_vision_model(id: &str) -> bool {
    let m = id.to_ascii_lowercase();
    m.contains("vl")
        || m.contains("vision")
        || m.contains("-4o")
        || m.starts_with("gpt-4o")
        || m.contains("glm-4v")
        || m.contains("glm-4.5v")
        || m.contains("claude-3")
        || m.contains("gemini")
        || m.contains("llava")
        || m.contains("pixtral")
        || m.contains("internvl")
}

/// 优先采用端点 `/models` 声明的 `supports_images` / `input_modalities`，缺失时才回退到模型名启发式。
pub fn remote_model_supports_vision(m: &wxlink_ai::catalog::RemoteModel) -> bool {
    if let Some(s) = m.supports_images {
        return s;
    }
    if let Some(mods) = &m.input_modalities {
        return mods.iter().any(|x| x.eq_ignore_ascii_case("image"));
    }
    looks_like_vision_model(&m.id)
}

/// 汇总今日/本月现金计费台账（供 `bot_status.billing` 返回给 GUI）。
pub fn snapshot_billing_json(quota_cfg: &QuotaConfig, quota_path: &Path) -> Value {
    json!({
        "quota": quota::snapshot_at(quota_path, quota_cfg),
        "note": "现金费用按成功返回的 usage 与模型单价累计（包月订阅/免费模式不计 token 现金）",
    })
}

/// 已读入内存的配额状态（已完成时间窗口滚动），供高频状态查询复用同一次读盘结果。
///
/// 包一层不透明结构的原因：`wxlink-engine` 不直接依赖 `wxlink-state`，
/// 通过本类型即可在缓存里保存 `QuotaState` 而不跨 crate 暴露状态类型路径。
#[derive(Debug, Clone)]
pub struct QuotaStateSnapshot {
    state: QuotaState,
}

/// 只读磁盘配额账本并在内存滚动到当前时间窗口（不拿写锁、不写回文件）。
pub fn read_quota_state_snapshot(quota_path: &Path) -> QuotaStateSnapshot {
    QuotaStateSnapshot {
        state: quota::read_state_at(quota_path),
    }
}

impl QuotaStateSnapshot {
    /// 由同一份已读状态生成与 `quota::snapshot_at` 完全一致的 JSON（纯内存格式化，不再读盘）。
    pub fn quota_json(&self, quota_cfg: &QuotaConfig, quota_path: &Path) -> Value {
        quota_json_from_state(&self.state, quota_cfg, quota_path)
    }

    /// 由同一份已读状态生成 `bot_status.billing` JSON，保证 `billing.quota` 与顶层配额一致。
    pub fn billing_json(&self, quota_cfg: &QuotaConfig, quota_path: &Path) -> Value {
        billing_json_from_state(&self.state, quota_cfg, quota_path)
    }
}

/// 纯组装 `billing` 字段：不读配额文件、不加跨进程锁，字段形状与 `snapshot_billing_json` 相同。
pub fn billing_json_from_state(
    st: &QuotaState,
    quota_cfg: &QuotaConfig,
    quota_path: &Path,
) -> Value {
    json!({
        "quota": quota_json_from_state(st, quota_cfg, quota_path),
        "note": "现金费用按成功返回的 usage 与模型单价累计（包月订阅/免费模式不计 token 现金）",
    })
}

/// 与 `wxlink-state` 内部 `snapshot_json_of` 逐字段对齐；一处字段变动两边必须同步核对。
fn quota_json_from_state(st: &QuotaState, cfg: &QuotaConfig, path: &Path) -> Value {
    let cache_rate = if st.prompt_tokens_today > 0 {
        Some(
            ((st.cache_hit_tokens_today as f64 * 100.0 / st.prompt_tokens_today as f64) * 10.0)
                .round()
                / 10.0,
        )
    } else {
        None
    };
    json!({
        "enabled": cfg.enabled,
        "calls_this_hour": st.calls_this_hour,
        "hour_limit": cfg.hour_limit(),
        "calls_today": st.calls_today,
        "day_limit": cfg.day_limit(),
        "cost_today": (st.cost_today * 10_000.0).round() / 10_000.0,
        "cost_limit": cfg.cost_limit(),
        "month_cost": (st.month_cost * 10_000.0).round() / 10_000.0,
        "prompt_tokens_today": st.prompt_tokens_today,
        "completion_tokens_today": st.completion_tokens_today,
        "cache_hit_tokens_today": st.cache_hit_tokens_today,
        "cache_hit_rate_percent": cache_rate,
        "judge_calls_today": st.judge_calls_today,
        "judge_cost_today": (st.judge_cost_today * 10_000.0).round() / 10_000.0,
        "by_model": st.by_model,
        "state_path": path.display().to_string(),
    })
}

/// 拉取端点模型目录并附上参考单价与视觉能力提示（返回 JSON 供 `bot_models` IPC 与 GUI 使用）。
pub fn fetch_catalog_enriched_json(
    base_url: &str,
    api_key: &str,
    timeout_secs: u64,
    cancel: &CancelFlag,
) -> Result<Value, String> {
    let models = wxlink_ai::catalog::fetch_models(base_url, api_key, timeout_secs, cancel)?;
    let items: Vec<Value> = models
        .into_iter()
        .map(|m| {
            let builtin = builtin_price(&m.id);
            let price = resolve_price(&m.id, PriceOverride::default());
            let vision = remote_model_supports_vision(&m);
            json!({
                "id": m.id,
                "owned_by": m.owned_by,
                "context_length": m.context_length,
                "max_output_tokens": m.max_output_tokens,
                "supports_vision_hint": vision,
                "price_input": price.input_per_million,
                "price_cache_hit": price.cache_hit_per_million,
                "price_output": price.output_per_million,
                "has_builtin_price": builtin.is_some(),
            })
        })
        .collect();
    let count = items.len();
    Ok(json!({
        "count": count,
        "models": items,
        "note": "价格为参考估算价（has_builtin_price=true 为内置人民币参考价，false 为保守默认价），选用后可保存前在模型价格栏修改",
    }))
}

pub fn fetch_balance_json(
    base_url: &str,
    api_key: &str,
    timeout_secs: u64,
    cancel: &CancelFlag,
) -> Result<Value, String> {
    let info = wxlink_ai::catalog::fetch_balance(base_url, api_key, timeout_secs, cancel)?;
    serde_json::to_value(info).map_err(|e| format!("序列化余额结果失败：{e}"))
}

/// 用默认配额路径生成汇总（供 engine 的 `bot_status.billing` 调用，不跨架构暴露 wxlink_state 类型）。
pub fn snapshot_billing_default_paths(quota_cfg: &wxlink_state::quota::QuotaConfig) -> Value {
    snapshot_billing_json(quota_cfg, &wxlink_state::quota::state_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vision_hint_matches_expected_models() {
        assert!(looks_like_vision_model("qwen-vl-plus"));
        assert!(looks_like_vision_model("gpt-4o-mini"));
        assert!(looks_like_vision_model("glm-4v-flash"));
        assert!(!looks_like_vision_model("deepseek-chat"));
        assert!(!looks_like_vision_model("qwen-plus"));
    }

    #[test]
    fn preloaded_quota_state_matches_snapshot_at_and_billing_shapes() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "wxlink-billing-preload-{}-{nanos}.json",
            std::process::id()
        ));
        let cfg = QuotaConfig {
            enabled: true,
            calls_per_hour: Some(42),
            calls_per_day: Some(420),
            daily_cost: Some(8.5),
        };
        let mut st = quota::read_state_at(&path);
        st.calls_today = 7;
        st.calls_this_hour = 3;
        st.cost_today = 0.123_456;
        st.month_cost = 1.234_56;
        st.prompt_tokens_today = 100;
        st.cache_hit_tokens_today = 25;
        st.judge_calls_today = 2;
        st.judge_cost_today = 0.005;
        st.by_model.insert("model-a".into(), Default::default());
        std::fs::write(&path, serde_json::to_vec(&st).unwrap()).unwrap();

        let preloaded = read_quota_state_snapshot(&path);
        assert_eq!(
            preloaded.quota_json(&cfg, &path),
            quota::snapshot_at(&path, &cfg)
        );
        assert_eq!(
            preloaded.billing_json(&cfg, &path),
            snapshot_billing_json(&cfg, &path)
        );
        assert_eq!(
            preloaded.billing_json(&cfg, &path)["quota"],
            preloaded.quota_json(&cfg, &path)
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn remote_vision_hint_prefers_endpoint_fields_over_name_heuristic() {
        let named_vl_no_cap = wxlink_ai::catalog::RemoteModel {
            id: "qwen-vl-plus".into(),
            owned_by: None,
            context_length: None,
            max_output_tokens: None,
            supports_images: Some(false),
            input_modalities: None,
        };
        assert!(!remote_model_supports_vision(&named_vl_no_cap));

        let kimi = wxlink_ai::catalog::RemoteModel {
            id: "kimi-k3.2-flash".into(),
            owned_by: None,
            context_length: None,
            max_output_tokens: None,
            supports_images: Some(true),
            input_modalities: Some(vec!["text".into(), "image".into()]),
        };
        assert!(remote_model_supports_vision(&kimi));

        let modalities_only = wxlink_ai::catalog::RemoteModel {
            input_modalities: Some(vec!["text".into(), "IMAGE".into()]),
            supports_images: None,
            ..kimi.clone()
        };
        assert!(remote_model_supports_vision(&modalities_only));

        let legacy_fallback = wxlink_ai::catalog::RemoteModel {
            supports_images: None,
            input_modalities: None,
            id: "kimi-k3.2-flash".into(),
            ..kimi
        };
        assert!(!remote_model_supports_vision(&legacy_fallback));
        let legacy_vl = wxlink_ai::catalog::RemoteModel {
            id: "qwen-vl-plus".into(),
            ..legacy_fallback
        };
        assert!(remote_model_supports_vision(&legacy_vl));
    }
}
