//! 模型 token 单价与按真实 `usage` 的精确计费（单位统一为 **人民币元 / 百万 tokens**）。
//!
//! # 为什么不用写死的「每千 token 0.002 元」
//!
//! - 缓存命中价和未命中价通常差 5～10 倍（例如 DeepSeek 命中缓存的输入价远低于未命中价），
//!   不计命中 token 会把每次上下文都按最贵价高估，用户没法判断真实账单；
//! - 主模型和备选模型价格完全不同，故障转移时按哪条模型计费必须跟着**实际应答的那条模型**走；
//! - 外币模型单价随汇率浮动，代码里硬编码美元汇率反而失真。这里只内置常见**人民币计价**模型的参考价，
//!   并允许在模型条目上用 `price_input` / `price_cache_hit` / `price_output`（元/百万 tokens）显式覆盖。
//!
//! # 单价优先级
//!
//! 显式 `price_*` 覆盖 > 内置人民币模型参考价（按模型名匹配）> 保守默认兜底价。
//! 显式指定了 `price_input` 但没指定 `price_cache_hit` 时，缓存命中回落为 `input` 单价（保守不给未声明的折扣）。

use serde::{Deserialize, Serialize};

/// 一组模型单价（人民币元 / 百万 tokens）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelPrice {
    pub input_per_million: f64,
    pub cache_hit_per_million: f64,
    pub output_per_million: f64,
}

/// 模型条目上的可选单价覆盖（`price_input` / `price_cache_hit` / `price_output`，单位元/百万 tokens）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct PriceOverride {
    pub input_per_million: Option<f64>,
    pub cache_hit_per_million: Option<f64>,
    pub output_per_million: Option<f64>,
}

impl PriceOverride {
    /// 校验单价非负有限（负单价会让费用越花越少，NaN 会让配额判断失效）。
    pub fn validate(&self, field_prefix: &str) -> Vec<String> {
        let mut out = Vec::new();
        for (name, val) in [
            ("price_input", self.input_per_million),
            ("price_cache_hit", self.price_cache_hit_per_million_alias()),
            ("price_output", self.output_per_million),
        ] {
            if let Some(v) = val {
                if !v.is_finite() || v < 0.0 {
                    out.push(format!("{field_prefix}.{name} 必须是非负有限数值（单位：元/百万 tokens），当前为 {v}"));
                }
            }
        }
        out
    }

    #[inline]
    fn price_cache_hit_per_million_alias(&self) -> Option<f64> {
        self.cache_hit_per_million
    }
}

/// 保守默认兜底单价（元/百万 tokens）：未识别模型或外币模型在没填覆盖价时按此保守估算。
pub const DEFAULT_FALLBACK_PRICE: ModelPrice = ModelPrice {
    input_per_million: 2.0,
    cache_hit_per_million: 2.0,
    output_per_million: 8.0,
};

/// 常见人民币计价模型参考价（元/百万 tokens）。
///
/// 仅为本地记账估算参考，模型定价可能随厂商活动调整；不准时在模型上填 `price_*` 覆盖即可。
pub fn builtin_price(model_name: &str) -> Option<ModelPrice> {
    let m = model_name.trim().to_ascii_lowercase();
    if m.is_empty() {
        return None;
    }
    let mk = |i: f64, h: f64, o: f64| {
        Some(ModelPrice {
            input_per_million: i,
            cache_hit_per_million: h,
            output_per_million: o,
        })
    };
    // DeepSeek 按量计费参考（元/百万 tokens）
    if m.starts_with("deepseek-reasoner") || m.starts_with("deepseek-r1") {
        return mk(2.0, 0.2, 3.0);
    }
    if m.starts_with("deepseek-chat")
        || m.starts_with("deepseek-v3")
        || m.starts_with("deepseek-v4")
        || m == "deepseek"
    {
        return mk(2.0, 0.2, 3.0);
    }
    // 通义千问按量参考（元/百万 tokens）
    if m.starts_with("qwen-turbo") {
        return mk(0.3, 0.3, 0.6);
    }
    if m.starts_with("qwen-plus") {
        return mk(0.8, 0.8, 2.0);
    }
    if m.starts_with("qwen-max") {
        return mk(2.4, 2.4, 9.6);
    }
    if m.starts_with("qwen-vl-plus") || m.starts_with("qwen2.5-vl") || m.starts_with("qwen3-vl") {
        return mk(1.0, 1.0, 2.5);
    }
    // 智谱常见按量参考（元/百万 tokens）
    if m.starts_with("glm-4-flash") || m.starts_with("glm-4.5-flash") {
        return mk(0.0, 0.0, 0.0);
    }
    if m.starts_with("glm-4.5-air") {
        return mk(0.8, 0.8, 2.0);
    }
    if m.starts_with("glm-4.5") || m.starts_with("glm-4.6") || m.starts_with("glm-4-plus") {
        return mk(2.0, 2.0, 8.0);
    }
    None
}

/// 按优先级解析模型实际生效的单价。
pub fn resolve_price(model_name: &str, over: PriceOverride) -> ModelPrice {
    let base = builtin_price(model_name).unwrap_or(DEFAULT_FALLBACK_PRICE);
    let input = over.input_per_million.unwrap_or(base.input_per_million);
    // 只有用户显式改了 input 却没给命中价、且该模型本来没有内置命中价参考时，才保守跟随 input；
    // 已知缓存价模型保留其内置缓存价（用户只改输入价时不至于把缓存折扣抹掉）。
    let cache_hit = match (
        over.cache_hit_per_million,
        over.input_per_million,
        builtin_price(model_name),
    ) {
        (Some(h), _, _) => h,
        (None, Some(_), None) => input,
        (None, _, _) => base.cache_hit_per_million,
    };
    let output = over.output_per_million.unwrap_or(base.output_per_million);
    ModelPrice {
        input_per_million: input.max(0.0),
        cache_hit_per_million: cache_hit.max(0.0),
        output_per_million: output.max(0.0),
    }
}

impl ModelPrice {
    /// 按一次调用的真实 token 用量计算现金费用（元）。
    ///
    /// 缓存命中部分按 `cache_hit_per_million`，其余输入按 `input_per_million`，输出按 `output_per_million`。
    /// 防御上游异常计数：命中数不超过 `prompt_tokens`；命中+未命中合计不超过 `prompt_tokens`。
    pub fn cost_tokens(
        &self,
        prompt_tokens: u64,
        completion_tokens: u64,
        cache_hit_tokens: Option<u64>,
        cache_miss_tokens: Option<u64>,
    ) -> f64 {
        let hit = cache_hit_tokens.unwrap_or(0).min(prompt_tokens);
        let miss = cache_miss_tokens
            .map(|m| m.min(prompt_tokens.saturating_sub(hit)))
            .unwrap_or_else(|| prompt_tokens.saturating_sub(hit));
        let raw = (hit as f64 * self.cache_hit_per_million
            + miss as f64 * self.input_per_million
            + completion_tokens as f64 * self.output_per_million)
            / 1_000_000.0;
        if raw.is_finite() && raw > 0.0 {
            raw
        } else {
            0.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_hit_and_miss_priced_separately() {
        let p = ModelPrice {
            input_per_million: 2.0,
            cache_hit_per_million: 0.2,
            output_per_million: 3.0,
        };
        // 100 万 prompt 中 80 万命中缓存（0.2 元/百万）、20 万未命中（2 元/百万），20 万输出（3 元/百万）：
        // 0.8*0.2 + 0.2*2.0 + 0.2*3.0 = 0.16 + 0.4 + 0.6 = 1.16 元
        let c = p.cost_tokens(1_000_000, 200_000, Some(800_000), None);
        assert!((c - 1.16).abs() < 1e-9, "{c}");
        // 未给命中数时全部按未命中价
        let c2 = p.cost_tokens(1_000_000, 0, None, None);
        assert!((c2 - 2.0).abs() < 1e-9);
        // 异常命中超过 prompt 数时夹紧不溢出
        let c3 = p.cost_tokens(100, 0, Some(999), Some(999));
        assert!(c3 <= 2.0 / 1_000_000.0 * 100.0 + 1e-15);
    }

    #[test]
    fn override_precedence_and_validation() {
        let p = resolve_price("deepseek-chat", PriceOverride::default());
        assert_eq!(p.input_per_million, 2.0);
        assert_eq!(p.cache_hit_per_million, 0.2);

        // 显式改 input 但保留内置 cache_hit（已知缓存模型）
        let p2 = resolve_price(
            "deepseek-chat",
            PriceOverride {
                input_per_million: Some(4.0),
                cache_hit_per_million: None,
                output_per_million: None,
            },
        );
        assert_eq!(p2.input_per_million, 4.0);
        assert_eq!(p2.cache_hit_per_million, 0.2);

        // 未知模型只给 input 时 cache_hit 保守跟随 input
        let p3 = resolve_price(
            "my-custom-model",
            PriceOverride {
                input_per_million: Some(5.0),
                cache_hit_per_million: None,
                output_per_million: None,
            },
        );
        assert_eq!(p3.input_per_million, 5.0);
        assert_eq!(p3.cache_hit_per_million, 5.0);
        assert_eq!(p3.output_per_million, 8.0);

        let bad = PriceOverride {
            input_per_million: Some(-1.0),
            cache_hit_per_million: Some(f64::NAN),
            output_per_million: None,
        };
        assert_eq!(bad.validate("llm").len(), 2);
    }
}
