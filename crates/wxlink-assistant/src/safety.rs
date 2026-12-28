//! 输入/输出内容安全过滤器：把配置里的词表和正则编译一次，运行时只做查表匹配。
//!
//! 为什么不每次回复临时编译正则：正则编译开销在毫秒级，在会话状态机里热路径每次重编译
//! 会拖慢回复。这里在 `SessionManager` 建实例与 `ConfigUpdated` 时构建一次并复用。

use regex::Regex;

use crate::config::SafetyConfig;

/// 编译后的内容安全过滤器。
#[derive(Debug, Default)]
pub struct SafetyFilter {
    input_words: Vec<WordEntry>,
    output_words: Vec<WordEntry>,
    output_regexes: Vec<(Regex, String)>,
}

impl SafetyFilter {
    pub fn new(cfg: &SafetyConfig) -> Result<Self, String> {
        let mut output_regexes = Vec::with_capacity(cfg.output_block_regex.len());
        for (i, pat) in cfg.output_block_regex.iter().enumerate() {
            let re = Regex::new(pat).map_err(|e| {
                format!(
                    "safety.output_block_regex 第 {} 条正则无效（{pat:?}）：{e}",
                    i + 1
                )
            })?;
            output_regexes.push((re, pat.clone()));
        }
        Ok(Self {
            input_words: collect_words(&cfg.input_block_words),
            output_words: collect_words(&cfg.output_block_words),
            output_regexes,
        })
    }

    /// 检查入站消息是否命中 `input_block_words`；命中返回屏蔽词原文。
    pub fn input_block_hit(&self, text: &str) -> Option<String> {
        word_hit(&self.input_words, text)
    }

    /// 检查候选出站回复是否命中拦截词或拦截正则；命中返回中文拦截原因（只给本地日志/诊断看）。
    pub fn output_block_reason(&self, text: &str) -> Option<String> {
        if let Some(w) = word_hit(&self.output_words, text) {
            return Some(format!("回复命中出站拦截词 {w:?}"));
        }
        for (re, pat) in &self.output_regexes {
            if re.is_match(text) {
                return Some(format!("回复命中出站拦截正则 {pat:?}"));
            }
        }
        None
    }

    /// 是否未配置任何规则（快速判断，避免无过滤时多做一次小写分配）。
    pub fn is_empty(&self) -> bool {
        self.input_words.is_empty()
            && self.output_words.is_empty()
            && self.output_regexes.is_empty()
    }
}

#[derive(Debug)]
struct WordEntry {
    lw: String,
    orig: String,
    /// 原词自身含大小写折叠（`w.to_lowercase() != w`）。
    foldable: bool,
}

fn collect_words(words: &[String]) -> Vec<WordEntry> {
    words
        .iter()
        .map(|w| w.trim())
        .filter(|w| !w.is_empty())
        .map(|w| {
            let lw = w.to_lowercase();
            let foldable = lw != w;
            WordEntry {
                lw,
                orig: w.to_string(),
                foldable,
            }
        })
        .collect()
}

/// `text.to_lowercase()` 是否与 `text` 逐字节相同（所有 char 的小写映射都是自身且单字符）。
fn lowercase_is_identity(text: &str) -> bool {
    text.chars().all(|c| {
        let mut it = c.to_lowercase();
        it.next() == Some(c) && it.next().is_none()
    })
}

fn word_hit(words: &[WordEntry], text: &str) -> Option<String> {
    if words.is_empty() {
        return None;
    }
    // 严格保持 `words` 顺序返回首个命中词：只有遇到「词含大小写折叠」或「文本存在大小写变化字符」
    // 时才惰性分配一次 `text.to_lowercase()` 并缓存复用；纯中文/小写文本 + 纯中文词全程零 String 分配。
    let mut lower_text: Option<String> = None;
    let mut ident: Option<bool> = None;
    for entry in words {
        if !entry.foldable && *ident.get_or_insert_with(|| lowercase_is_identity(text)) {
            if text.contains(entry.lw.as_str()) {
                return Some(entry.orig.clone());
            }
            continue;
        }
        let lt = lower_text.get_or_insert_with(|| text.to_lowercase());
        if lt.contains(entry.lw.as_str()) {
            return Some(entry.orig.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_input_case_insensitive_and_output_regex() {
        let f = SafetyFilter::new(&SafetyConfig {
            input_block_words: vec!["NSFW词".into()],
            output_block_words: vec!["禁发句".into()],
            output_block_regex: vec![r"密码是\s*\d+".into()],
        })
        .unwrap();
        assert!(f.input_block_hit("聊聊 nsfw词 怎么样").is_some());
        assert!(f.input_block_hit("正常聊天").is_none());
        assert!(f.output_block_reason("前面 禁发句 后面").is_some());
        assert!(f.output_block_reason("密码是 123456").is_some());
        assert!(f.output_block_reason("正常回复 123").is_none());
    }

    #[test]
    fn invalid_regex_is_reported_with_index() {
        let err = SafetyFilter::new(&SafetyConfig {
            output_block_regex: vec!["(".into()],
            ..Default::default()
        })
        .err()
        .unwrap_or_default();
        assert!(err.contains("第 1 条"), "{err}");
    }
}

#[cfg(test)]
mod word_hit_fuzz_tests {
    use super::{collect_words, word_hit};

    #[test]
    fn fuzz_word_hit_matches_old_full_lowercase_and_order_on_20k_inputs() {
        let dict = [
            "NSFW词",
            "银行卡密码",
            "Secret",
            "ss",
            "ß",
            "İ",
            "ǅ",
            "I",
            "ı",
            "Σ",
            "σ",
            "ς",
            "STOP",
            "停用",
        ];
        let pool = [
            "NSFW",
            "nsfw",
            "词",
            "银行卡",
            "密码",
            "secret",
            "Secret",
            "SECRET",
            "s",
            "ss",
            "ß",
            "ẞ",
            "İ",
            "i\u{307}",
            "ǅ",
            "dž",
            "Ǆ",
            "I",
            "i",
            "ı",
            "Σ",
            "σ",
            "ς",
            "STOP",
            "stop",
            "停用",
            "a",
            "中",
        ];
        let mut seed = 0xdead_beef_1234_5678u64;
        for _ in 0..2_000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let nd = (seed >> 56) as usize % 6;
            let mut cfg_words = Vec::new();
            for _ in 0..nd {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(7);
                let i = ((seed >> 32) as usize) % dict.len();
                cfg_words.push(dict[i].to_string());
            }
            let entries = collect_words(&cfg_words);

            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(13);
            let nt = (seed >> 56) as usize % 20;
            let mut text = String::new();
            for _ in 0..nt {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(19);
                let i = ((seed >> 32) as usize) % pool.len();
                text.push_str(pool[i]);
            }

            let lower = text.to_lowercase();
            let expected = cfg_words
                .iter()
                .map(|w| w.trim())
                .filter(|w| !w.is_empty())
                .find(|w| lower.contains(w.to_lowercase().as_str()))
                .map(|w| w.to_string());
            assert_eq!(
                word_hit(&entries, &text),
                expected,
                "不一致输入: {text:?} 词表={cfg_words:?}"
            );
        }
    }
}
