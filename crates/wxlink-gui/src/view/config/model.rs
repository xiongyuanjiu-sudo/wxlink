//! 配置模型：把 bot-config.toml 变成可编辑的表单，改完还写回**带注释的原文**。
//!
//! # 为什么不用「反序列化成结构体 -> 改了再序列化回去」
//!
//! 那会把文件里所有注释和手写排版全部抹掉。用户的 bot-config.toml 里
//! 有大量解释性注释（为什么这么配、坑在哪），第一次在 GUI 里点保存就全没了
//! —— 这是不可接受的数据损失。
//!
//! 所以用 `toml_edit`：它是「保留格式的 TOML 文档」。
//! 我们在文档上**原地改值**，注释、空行、键的顺序、多行字符串的写法
//! 全部原样保留。
//!
//! # 核心不变式：改一个字段只影响那一个字段
//!
//! `apply()` 里每个 setter 都是「先读当前值，**相同就跳过**」。
//! 这条规则不是优化，是正确性要求：
//!
//! - `system_prompt` 在文件里是三引号多行字符串。
//!   如果无条件重写成单行双引号，整个文件可读性就毁了。
//! - `daily_cost = 5.0` 如果重写成 `5`，虽然语义相同，但 diff 会变脏。
//! - 浮点数 `0.85f32` 存成 f64 是 `0.8500000238418579`，
//!   无条件重写就会把文件里那个干净的 `0.85` 换成一串尾巴。
//!
//! 所以「没改就不写」是**必须**的，测试 `apply_is_noop_on_unchanged_config` 守着它。
//!
//! # 表单和原文谁说了算
//!
//! - 用户动表单控件 -> 表单是源，`apply()` 把表单投影到原文上
//! - 用户动原始文本框 -> 文本框是源，`from_toml()` 重新解析出表单
//!
//! 两个方向都不丢注释，因为投影是从**当前原文**出发的，不是从零构造。

use std::collections::BTreeSet;

use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table};

/// 上下文 token 硬上限。
///
/// # 为什么这里写字面量而不是引 wxlink_core
///
/// GUI 不该依赖 wxlink-core（那会把整套注入相关依赖拉进界面）。
/// 这个数字是**协议级约定**，两处一起改，有测试盯着
/// `hard_cap_matches_core`。
pub const MAX_CONTEXT_TOKENS: usize = 150_000;

/// 一条规则：关键词 -> 回复。
///
/// 用 Vec 而不是 BTreeMap：要保留文件里的书写顺序。用户按语义分组写过，
/// 排序会打断他的思路，也让 diff 全是噪音。
#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub key: String,
    pub reply: String,
}

/// LLM 配额。
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaForm {
    pub enabled: bool,
    pub calls_per_hour: u32,
    pub calls_per_day: u32,
    pub daily_cost: f64,
}

impl Default for QuotaForm {
    fn default() -> Self {
        // 与 wxlink_core::quota 的默认值保持一致。
        //
        // 这里**故意写死而不是引用常量**：GUI 不该依赖 wxlink-core
        // （那会把注入相关的整套依赖拉进界面），而这三个数字是协议级约定，
        // 改动频率极低。改的时候两处一起改，有测试盯着。
        Self {
            enabled: true,
            calls_per_hour: 30,
            calls_per_day: 200,
            daily_cost: 5.0,
        }
    }
}

/// 备选模型条目（`[[llm.fallback_models]]`）。
///
/// `timeout_secs` 用 `0` 表示继承主接口超时，而不是 `Option<u64>`：
/// 表单每次重绘都要把 `&mut u64` 直接交给 `DragValue`，用 0 表示「没单独配」
/// 可以省去临时缓冲同步；写 TOML 时 `0` 省略该键、`>0` 写整数，往返稳定。
#[derive(Debug, Clone, PartialEq)]
pub struct FallbackModelForm {
    pub model: String,
    /// 空 = 继承主 `base_url`（不写进 TOML）。
    pub base_url: String,
    /// 空 = 继承主 `api_key`（不写进 TOML）。
    pub api_key: String,
    /// 0 = 继承主 `timeout_secs`（不写进 TOML）；>0 写整数秒数。
    pub timeout_secs: u64,
    pub price_input: Option<f64>,
    pub price_cache_hit: Option<f64>,
    pub price_output: Option<f64>,
    pub billing_mode: String,
}

impl Default for FallbackModelForm {
    fn default() -> Self {
        Self {
            model: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            timeout_secs: 0,
            price_input: None,
            price_cache_hit: None,
            price_output: None,
            billing_mode: "metered".into(),
        }
    }
}

/// LLM 设置。
#[derive(Debug, Clone, PartialEq)]
pub struct LlmForm {
    pub enabled: bool,
    pub base_url: String,
    /// 可能是 ${WXLINK_LLM_KEY} 这种环境变量占位符，原样显示不要展开。
    pub api_key: String,
    pub model: String,
    pub max_tokens: u32,
    pub temperature: f64,
    /// 核采样阈值（0.0..=1.0），None = 跟随模型默认、不写进 TOML。
    pub top_p: Option<f64>,
    /// 存在惩罚（-2.0..=2.0），None = 跟随模型默认、不写进 TOML。
    pub presence_penalty: Option<f64>,
    pub timeout_secs: u64,
    /// 主模型失败时按顺序切换的备选模型（`[[llm.fallback_models]]`）。
    pub fallback_models: Vec<FallbackModelForm>,

    /// 上下文 token 上限（超了会自动压缩）。**硬天花板 150000**。
    pub context_tokens: usize,
    /// 最近多少条保原文。
    pub context_recent: usize,
    /// 在默认活人设/自定义 system_prompt 之后追加的补充要求。
    pub persona_extra: String,
    /// 单条回复最大字符数上限（默认 500）。
    pub max_reply_chars: usize,
    pub system_prompt: String,
    /// 输入未命中缓存单价覆盖（元/百万 tokens）；None = 内置参考价/默认价。
    pub price_input: Option<f64>,
    /// 缓存命中输入单价覆盖（元/百万 tokens）。
    pub price_cache_hit: Option<f64>,
    /// 输出单价覆盖（元/百万 tokens）。
    pub price_output: Option<f64>,
    /// 计费模式：`"metered"`（默认按量）/ `"subscription"`（包月订阅，现金记 0）/ `"free"`（本地免费）。
    pub billing_mode: String,
    pub quota: QuotaForm,
}

impl Default for LlmForm {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: String::new(),
            api_key: String::new(),
            model: String::new(),
            max_tokens: wxlink_ipc::DEFAULT_LLM_MAX_TOKENS,
            temperature: (wxlink_ipc::DEFAULT_LLM_TEMPERATURE as f64 * 100.0).round() / 100.0,
            top_p: None,
            presence_penalty: None,
            timeout_secs: wxlink_ipc::DEFAULT_LLM_TIMEOUT_SECS,
            fallback_models: Vec::new(),
            context_tokens: wxlink_ipc::DEFAULT_CONTEXT_TOKENS,
            context_recent: wxlink_ipc::DEFAULT_CONTEXT_RECENT,
            persona_extra: String::new(),
            max_reply_chars: 500,
            system_prompt: String::new(),
            price_input: None,
            price_cache_hit: None,
            price_output: None,
            billing_mode: "metered".into(),
            quota: QuotaForm::default(),
        }
    }
}

/// 一套命名的人设预设（`[personas."<name>"]`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PersonaPresetForm {
    /// 子表键名（不在 TOML 子表内部重复写 `name`）。
    pub name: String,
    /// 空 = 基于内置活人设。
    pub system_prompt: String,
    pub persona_extra: String,
}

/// 主动插话（看气氛说话）配置 `[active_reply]`。
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveReplyForm {
    pub enable: bool,
    pub probability: f64,
    pub interest_keywords: Vec<String>,
    pub interest_probability: f64,
    pub cooldown_secs: u64,
    pub hourly_limit: u32,
}

impl Default for ActiveReplyForm {
    fn default() -> Self {
        Self {
            enable: false,
            probability: 0.15,
            interest_keywords: Vec::new(),
            interest_probability: 0.5,
            cooldown_secs: 45,
            hourly_limit: 10,
        }
    }
}

/// 分段回复（多气泡拟真发送）配置 `[segmented_reply]`。
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentedReplyForm {
    pub enable: bool,
    pub split_words: Vec<String>,
    pub only_llm: bool,
    pub max_segments: usize,
    pub min_chars: usize,
    pub max_split_chars: usize,
    pub interval_mode: String,
    pub interval_ms_min: u64,
    pub interval_ms_max: u64,
}

impl Default for SegmentedReplyForm {
    fn default() -> Self {
        Self {
            enable: false,
            split_words: vec!["||".into(), "｜｜".into()],
            only_llm: true,
            max_segments: 3,
            min_chars: 2,
            max_split_chars: 200,
            interval_mode: "random".into(),
            interval_ms_min: 400,
            interval_ms_max: 1200,
        }
    }
}

/// 多模态图片理解 `[multimodal]`（默认关闭，键名与后端 `MultimodalConfig` 一字不差）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultimodalForm {
    pub enable: bool,
    pub trigger_on_image: bool,
    pub max_images_per_turn: usize,
    pub max_image_edge: u32,
    pub jpeg_quality: u8,
    pub include_recent_images: bool,
    pub image_only_prompt: String,
    pub vision_fallback_text_only: bool,
}

impl Default for MultimodalForm {
    fn default() -> Self {
        Self {
            enable: false,
            trigger_on_image: true,
            max_images_per_turn: 2,
            max_image_edge: 1280,
            jpeg_quality: 80,
            include_recent_images: false,
            image_only_prompt: String::new(),
            vision_fallback_text_only: true,
        }
    }
}

/// 现代化智能体工具循环 `[agent]`（默认关闭，键名与后端 `AgentConfig` 一字不差）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentForm {
    pub enabled: bool,
    pub max_steps: usize,
    pub max_tool_calls_per_turn: usize,
    pub allow_memory_write: bool,
    pub allow_mood_adjust: bool,
    pub allow_history_search: bool,
    pub allow_group_info: bool,
    pub allow_moments: bool,
    pub allow_favorites: bool,
    pub tool_result_max_chars: usize,
}

impl Default for AgentForm {
    fn default() -> Self {
        Self {
            enabled: false,
            max_steps: 4,
            max_tool_calls_per_turn: 6,
            allow_memory_write: true,
            allow_mood_adjust: true,
            allow_history_search: true,
            allow_group_info: true,
            allow_moments: false,
            allow_favorites: false,
            tool_result_max_chars: 2000,
        }
    }
}

/// 内容安全过滤 `[safety]`。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SafetyForm {
    pub input_block_words: Vec<String>,
    pub output_block_words: Vec<String>,
    pub output_block_regex: Vec<String>,
}

/// 整个配置的可编辑视图。
///
/// 界面按二级分区组织卡片，字段顺序不再严格等于界面顺序。
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigForm {
    /// 要监控的会话。空 = 不监控（等于 bot 不工作）。
    pub targets: Vec<String>,
    /// 发送白名单。空 = 拒绝一切发送。
    pub allow: Vec<String>,
    /// 草稿模式（先审后发）：优先级高于顶栏 live/dry-run；默认 false（与后端 `#[serde(default)]` 一致）。
    pub draft_mode: bool,
    pub reply_in_group: bool,
    pub reply_in_group_only_at: bool,
    /// 在仅 @ 模式下是否同时响应消息点名（当前人设名）或直接引用我的消息。
    pub reply_in_group_on_name: bool,
    /// 同群两次自动回复的最小冷却间隔（秒，0 = 关）。
    pub group_cooldown_secs: u64,
    /// 检测到人工发送消息后自动暂停回复的秒数（0 = 关）。
    pub human_takeover_secs: u64,
    /// 忽略的发送者 wxid / 昵称。
    pub ignore_senders: Vec<String>,
    /// 群消息回复到哪个会话。空 = 用消息来源会话。
    pub group_target: Option<String>,
    pub fallback: Option<String>,
    /// 多条轮换兜底回复。
    pub fallbacks: Vec<String>,
    pub keywords: Vec<Rule>,
    pub contains: Vec<Rule>,
    pub admins: Vec<String>,
    /// 会话指令前缀（默认 `"/"`，空串 = 关闭指令）。
    pub command_prefix: String,
    pub wake_prefixes: Vec<String>,
    pub ignore_at_all: bool,
    /// `"queue"` 或 `"steer"`。
    pub follow_up_mode: String,
    /// 默认使用的 `[personas]` 预设名；None = 用 `[llm].system_prompt` 原逻辑。
    pub persona: Option<String>,
    pub active_reply: ActiveReplyForm,
    pub segmented_reply: SegmentedReplyForm,
    pub regex: Vec<Rule>,
    pub personas: Vec<PersonaPresetForm>,
    pub safety: SafetyForm,
    pub multimodal: MultimodalForm,
    pub agent: AgentForm,
    /// None = 文件里没有 [llm] 段 = 纯规则模式。
    pub llm: Option<LlmForm>,
    pub resident: bool,
    /// 注入方式：`"standard"`（默认 LoadLibrary）或 `"reflective"`（反射手工映射）。
    pub inject_mode: String,
}

impl Default for ConfigForm {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            allow: Vec::new(),
            draft_mode: false,
            reply_in_group: false,
            reply_in_group_only_at: false,
            reply_in_group_on_name: false,
            group_cooldown_secs: 0,
            human_takeover_secs: 0,
            ignore_senders: Vec::new(),
            group_target: None,
            fallback: None,
            fallbacks: Vec::new(),
            keywords: Vec::new(),
            contains: Vec::new(),
            admins: Vec::new(),
            command_prefix: "/".into(),
            wake_prefixes: Vec::new(),
            ignore_at_all: false,
            follow_up_mode: "queue".into(),
            persona: None,
            active_reply: ActiveReplyForm::default(),
            segmented_reply: SegmentedReplyForm::default(),
            regex: Vec::new(),
            personas: Vec::new(),
            safety: SafetyForm::default(),
            multimodal: MultimodalForm::default(),
            agent: AgentForm::default(),
            llm: None,
            resident: false,
            inject_mode: "standard".into(),
        }
    }
}

// ─────────── 读：原文 -> 表单 ───────────

/// 从 TOML 原文解析出表单。
///
/// # 为什么缺字段不报错
///
/// 用户在编辑器里打到一半就是非法 TOML。这时候要能显示「目前能认出的部分」
/// 而不是整块变红。缺的字段用默认值，语义问题交给 engine 的完整校验去报。
pub fn from_toml(text: &str) -> Result<ConfigForm, String> {
    let doc: DocumentMut = text.parse().map_err(|e| format!("TOML 语法错误: {e}"))?;
    Ok(from_table(doc.as_table()))
}

fn from_table(root: &Table) -> ConfigForm {
    let d = ConfigForm::default();
    ConfigForm {
        targets: read_str_array(root, "targets"),
        allow: read_str_array(root, "allow"),
        draft_mode: read_bool(root, "draft_mode").unwrap_or(d.draft_mode),
        reply_in_group: read_bool(root, "reply_in_group").unwrap_or(false),
        reply_in_group_only_at: read_bool(root, "reply_in_group_only_at").unwrap_or(false),
        reply_in_group_on_name: read_bool(root, "reply_in_group_on_name").unwrap_or(false),
        group_cooldown_secs: read_int(root, "group_cooldown_secs")
            .map(|v| v.max(0) as u64)
            .unwrap_or(0),
        human_takeover_secs: read_int(root, "human_takeover_secs")
            .map(|v| v.max(0) as u64)
            .unwrap_or(0),
        ignore_senders: read_str_array(root, "ignore_senders"),
        group_target: read_str(root, "group_target"),
        fallback: read_str(root, "fallback"),
        fallbacks: read_str_array(root, "fallbacks"),
        keywords: read_rules(root, "keywords"),
        contains: read_rules(root, "contains"),
        admins: read_str_array(root, "admins"),
        command_prefix: read_str(root, "command_prefix").unwrap_or(d.command_prefix),
        wake_prefixes: read_str_array(root, "wake_prefixes"),
        ignore_at_all: read_bool(root, "ignore_at_all").unwrap_or(false),
        follow_up_mode: read_str(root, "follow_up_mode").unwrap_or(d.follow_up_mode),
        persona: read_str(root, "persona"),
        active_reply: root
            .get("active_reply")
            .and_then(Item::as_table)
            .map(from_active_reply_table)
            .unwrap_or_default(),
        segmented_reply: root
            .get("segmented_reply")
            .and_then(Item::as_table)
            .map(from_segmented_reply_table)
            .unwrap_or_default(),
        regex: read_rules(root, "regex"),
        personas: read_personas(root),
        safety: root
            .get("safety")
            .and_then(Item::as_table)
            .map(from_safety_table)
            .unwrap_or_default(),
        multimodal: root
            .get("multimodal")
            .and_then(Item::as_table)
            .map(from_multimodal_table)
            .unwrap_or_default(),
        agent: root
            .get("agent")
            .and_then(Item::as_table)
            .map(from_agent_table)
            .unwrap_or_default(),
        llm: root.get("llm").and_then(Item::as_table).map(from_llm_table),
        resident: read_bool(root, "resident").unwrap_or(false),
        inject_mode: read_str(root, "inject_mode").unwrap_or(d.inject_mode),
    }
}

fn from_active_reply_table(t: &Table) -> ActiveReplyForm {
    let d = ActiveReplyForm::default();
    ActiveReplyForm {
        enable: read_bool(t, "enable").unwrap_or(d.enable),
        probability: read_float(t, "probability").unwrap_or(d.probability),
        interest_keywords: read_str_array(t, "interest_keywords"),
        interest_probability: read_float(t, "interest_probability")
            .unwrap_or(d.interest_probability),
        cooldown_secs: read_int(t, "cooldown_secs")
            .map(|v| v.max(0) as u64)
            .unwrap_or(d.cooldown_secs),
        hourly_limit: read_int(t, "hourly_limit")
            .map(|v| v.max(0) as u32)
            .unwrap_or(d.hourly_limit),
    }
}

fn from_segmented_reply_table(t: &Table) -> SegmentedReplyForm {
    let d = SegmentedReplyForm::default();
    SegmentedReplyForm {
        enable: read_bool(t, "enable").unwrap_or(d.enable),
        // split_words 默认不是空数组：缺键时必须给默认分隔词，否则
        // 表单读出来就不等于 Default，apply 会把默认分隔词写进没配过的文件。
        split_words: if t.get("split_words").and_then(Item::as_array).is_some() {
            read_str_array(t, "split_words")
        } else {
            d.split_words.clone()
        },
        only_llm: read_bool(t, "only_llm").unwrap_or(d.only_llm),
        max_segments: read_int(t, "max_segments")
            .map(|v| v.max(0) as usize)
            .unwrap_or(d.max_segments),
        min_chars: read_int(t, "min_chars")
            .map(|v| v.max(0) as usize)
            .unwrap_or(d.min_chars),
        max_split_chars: read_int(t, "max_split_chars")
            .map(|v| v.max(0) as usize)
            .unwrap_or(d.max_split_chars),
        interval_mode: read_str(t, "interval_mode").unwrap_or(d.interval_mode),
        interval_ms_min: read_int(t, "interval_ms_min")
            .map(|v| v.max(0) as u64)
            .unwrap_or(d.interval_ms_min),
        interval_ms_max: read_int(t, "interval_ms_max")
            .map(|v| v.max(0) as u64)
            .unwrap_or(d.interval_ms_max),
    }
}

fn from_multimodal_table(t: &Table) -> MultimodalForm {
    let d = MultimodalForm::default();
    MultimodalForm {
        enable: read_bool(t, "enable").unwrap_or(d.enable),
        trigger_on_image: read_bool(t, "trigger_on_image").unwrap_or(d.trigger_on_image),
        max_images_per_turn: read_int(t, "max_images_per_turn")
            .map(|v| v.clamp(1, 4) as usize)
            .unwrap_or(d.max_images_per_turn),
        max_image_edge: read_int(t, "max_image_edge")
            .map(|v| v.clamp(256, 4096) as u32)
            .unwrap_or(d.max_image_edge),
        jpeg_quality: read_int(t, "jpeg_quality")
            .map(|v| v.clamp(50, 95) as u8)
            .unwrap_or(d.jpeg_quality),
        include_recent_images: read_bool(t, "include_recent_images")
            .unwrap_or(d.include_recent_images),
        image_only_prompt: read_str(t, "image_only_prompt").unwrap_or_default(),
        vision_fallback_text_only: read_bool(t, "vision_fallback_text_only")
            .unwrap_or(d.vision_fallback_text_only),
    }
}

fn from_agent_table(t: &Table) -> AgentForm {
    let d = AgentForm::default();
    AgentForm {
        enabled: read_bool(t, "enabled").unwrap_or(d.enabled),
        max_steps: read_int(t, "max_steps")
            .map(|v| v.clamp(1, 8) as usize)
            .unwrap_or(d.max_steps),
        max_tool_calls_per_turn: read_int(t, "max_tool_calls_per_turn")
            .map(|v| v.clamp(1, 16) as usize)
            .unwrap_or(d.max_tool_calls_per_turn),
        allow_memory_write: read_bool(t, "allow_memory_write").unwrap_or(d.allow_memory_write),
        allow_mood_adjust: read_bool(t, "allow_mood_adjust").unwrap_or(d.allow_mood_adjust),
        allow_history_search: read_bool(t, "allow_history_search")
            .unwrap_or(d.allow_history_search),
        allow_group_info: read_bool(t, "allow_group_info").unwrap_or(d.allow_group_info),
        allow_moments: read_bool(t, "allow_moments").unwrap_or(d.allow_moments),
        allow_favorites: read_bool(t, "allow_favorites").unwrap_or(d.allow_favorites),
        tool_result_max_chars: read_int(t, "tool_result_max_chars")
            .map(|v| v.clamp(200, 8000) as usize)
            .unwrap_or(d.tool_result_max_chars),
    }
}

fn from_safety_table(t: &Table) -> SafetyForm {
    SafetyForm {
        input_block_words: read_str_array(t, "input_block_words"),
        output_block_words: read_str_array(t, "output_block_words"),
        output_block_regex: read_str_array(t, "output_block_regex"),
    }
}

fn read_personas(root: &Table) -> Vec<PersonaPresetForm> {
    let Some(tbl) = root.get("personas").and_then(Item::as_table) else {
        return Vec::new();
    };
    // 保持文档里的书写顺序；跳过非子表的值，不替用户删掉它们。
    tbl.iter()
        .filter_map(|(name, item)| {
            let sub = item.as_table()?;
            Some(PersonaPresetForm {
                name: name.to_string(),
                system_prompt: read_str(sub, "system_prompt").unwrap_or_default(),
                persona_extra: read_str(sub, "persona_extra").unwrap_or_default(),
            })
        })
        .collect()
}

fn from_llm_table(t: &Table) -> LlmForm {
    let d = LlmForm::default();
    LlmForm {
        enabled: read_bool(t, "enabled").unwrap_or(d.enabled),
        base_url: read_str(t, "base_url").unwrap_or_default(),
        api_key: read_str(t, "api_key").unwrap_or_default(),
        model: read_str(t, "model").unwrap_or_default(),
        max_tokens: read_int(t, "max_tokens")
            .map(|v| v.max(0) as u32)
            .unwrap_or(d.max_tokens),
        temperature: read_float(t, "temperature").unwrap_or(d.temperature),
        top_p: read_float(t, "top_p"),
        presence_penalty: read_float(t, "presence_penalty"),
        price_input: read_float(t, "price_input"),
        price_cache_hit: read_float(t, "price_cache_hit"),
        price_output: read_float(t, "price_output"),
        billing_mode: read_str(t, "billing_mode")
            .map(|s| {
                if s.trim().is_empty() {
                    "metered".to_string()
                } else {
                    s
                }
            })
            .unwrap_or_else(|| "metered".to_string()),
        timeout_secs: read_int(t, "timeout_secs")
            .map(|v| v.max(0) as u64)
            .unwrap_or(d.timeout_secs),
        fallback_models: read_fallback_models(t),
        context_tokens: read_int(t, "context_tokens")
            .map(|v| v.clamp(1_000, MAX_CONTEXT_TOKENS as i64) as usize)
            .unwrap_or(d.context_tokens),
        context_recent: read_int(t, "context_recent")
            .map(|v| v.clamp(0, 50) as usize)
            .unwrap_or(d.context_recent),
        persona_extra: read_str(t, "persona_extra").unwrap_or_default(),
        max_reply_chars: read_int(t, "max_reply_chars")
            .map(|v| v.clamp(50, 2000) as usize)
            .unwrap_or(d.max_reply_chars),
        system_prompt: read_str(t, "system_prompt").unwrap_or_default(),
        quota: t
            .get("quota")
            .and_then(Item::as_table)
            .map(from_quota_table)
            .unwrap_or_default(),
    }
}

fn read_fallback_models(t: &Table) -> Vec<FallbackModelForm> {
    t.get("fallback_models")
        .and_then(Item::as_array_of_tables)
        .map(|aot| {
            aot.iter()
                .map(|tb| FallbackModelForm {
                    model: read_str(tb, "model").unwrap_or_default(),
                    base_url: read_str(tb, "base_url").unwrap_or_default(),
                    api_key: read_str(tb, "api_key").unwrap_or_default(),
                    timeout_secs: read_int(tb, "timeout_secs")
                        .map(|v| v.max(0) as u64)
                        .unwrap_or(0),
                    price_input: read_float(tb, "price_input"),
                    price_cache_hit: read_float(tb, "price_cache_hit"),
                    price_output: read_float(tb, "price_output"),
                    billing_mode: read_str(tb, "billing_mode")
                        .map(|s| {
                            if s.trim().is_empty() {
                                "metered".to_string()
                            } else {
                                s
                            }
                        })
                        .unwrap_or_else(|| "metered".to_string()),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn from_quota_table(t: &Table) -> QuotaForm {
    let d = QuotaForm::default();
    QuotaForm {
        enabled: read_bool(t, "enabled").unwrap_or(d.enabled),
        calls_per_hour: read_int(t, "calls_per_hour")
            .map(|v| v.max(0) as u32)
            .unwrap_or(d.calls_per_hour),
        calls_per_day: read_int(t, "calls_per_day")
            .map(|v| v.max(0) as u32)
            .unwrap_or(d.calls_per_day),
        daily_cost: read_float(t, "daily_cost").unwrap_or(d.daily_cost),
    }
}

fn read_str_array(t: &Table, key: &str) -> Vec<String> {
    t.get(key)
        .and_then(Item::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn read_rules(t: &Table, key: &str) -> Vec<Rule> {
    let Some(tbl) = t.get(key).and_then(Item::as_table) else {
        return Vec::new();
    };
    tbl.iter()
        .filter_map(|(k, v)| {
            v.as_str().map(|s| Rule {
                key: k.to_string(),
                reply: s.to_string(),
            })
        })
        .collect()
}

fn read_str(t: &Table, key: &str) -> Option<String> {
    t.get(key).and_then(Item::as_str).map(str::to_string)
}

fn read_bool(t: &Table, key: &str) -> Option<bool> {
    t.get(key).and_then(Item::as_bool)
}

fn read_int(t: &Table, key: &str) -> Option<i64> {
    t.get(key).and_then(Item::as_integer)
}

fn read_float(t: &Table, key: &str) -> Option<f64> {
    let v = t.get(key)?;
    // TOML 里 `temperature = 1` 是整数，而字段要 f64。as_float() 对整数
    // 返回 None，所以整数也得当浮点用 —— 否则用户写成 1 就静默变成默认值 0.85。
    v.as_float().or_else(|| v.as_integer().map(|i| i as f64))
}

// ─────────── 写：表单 -> 原文（保留注释） ───────────

/// 把表单投影到 TOML 原文上，返回新的原文。
///
/// 输入是**用户当前看到的原文**，不是重新构造的空文档 ——
/// 这样没被表单覆盖的键（比如未来新增的字段、用户手写的实验性配置）原样保留。
pub fn apply(form: &ConfigForm, text: &str) -> Result<String, String> {
    let mut doc: DocumentMut = text.parse().map_err(|e| format!("TOML 语法错误: {e}"))?;

    {
        let root = doc.as_table_mut();
        write_str_array(root, "targets", &form.targets);
        write_str_array(root, "allow", &form.allow);
        // draft_mode 后端缺省同样为 false：原文没写且未开时不补 `draft_mode = false`，守住逐字节 noop。
        write_bool_if_true_or_present(root, "draft_mode", form.draft_mode);
        // 后端 `reply_in_group` 缺省就是 false：原文没写且表单未改时不要凭空补一行
        // `reply_in_group = false`，否则空配置/最小配置的逐字节 noop 守不住。
        write_bool_if_true_or_present(root, "reply_in_group", form.reply_in_group);
        write_bool_if_true_or_present(root, "reply_in_group_only_at", form.reply_in_group_only_at);
        write_bool_if_true_or_present(root, "reply_in_group_on_name", form.reply_in_group_on_name);
        write_int_if_nonzero_or_present(
            root,
            "group_cooldown_secs",
            form.group_cooldown_secs as i64,
        );
        write_int_if_nonzero_or_present(
            root,
            "human_takeover_secs",
            form.human_takeover_secs as i64,
        );
        write_opt_str_array(root, "ignore_senders", &form.ignore_senders);
        write_opt_str(root, "group_target", form.group_target.as_deref());
        write_opt_str(root, "fallback", form.fallback.as_deref());
        write_opt_str_array(root, "fallbacks", &form.fallbacks);
        write_rules(root, "keywords", &form.keywords);
        write_rules(root, "contains", &form.contains);
        write_nonempty_str_array(root, "admins", &form.admins);
        write_str_if_nondefault_or_present(root, "command_prefix", &form.command_prefix, "/");
        write_nonempty_str_array(root, "wake_prefixes", &form.wake_prefixes);
        write_bool_if_true_or_present(root, "ignore_at_all", form.ignore_at_all);
        write_str_if_nondefault_or_present(root, "follow_up_mode", &form.follow_up_mode, "queue");
        write_opt_str(root, "persona", form.persona.as_deref());
        write_rules(root, "regex", &form.regex);
        write_personas(root, &form.personas);
        write_active_reply(root, &form.active_reply);
        write_segmented_reply(root, &form.segmented_reply);
        write_safety(root, &form.safety);
        write_multimodal(root, &form.multimodal);
        write_agent(root, &form.agent);

        // ★ resident 只在 true 时写，false 时删键 —— 不能无条件写 false。
        //
        // # 这是一条契约测试抓出来的真 bug
        //
        // 第一版写的是 `write_bool(root, "resident", form.resident)`，
        // 于是「打开配置、什么都不改、点保存」会给用户的文件多塞一行
        // `resident = false`。
        //
        // 更糟的是它会**破坏幂等性**：`apply_is_noop_on_unchanged_config`
        // 这条测试断言「未改动的配置重新投影必须完全相同」，立刻变红。
        //
        // # 为什么删键而不是写 false
        //
        // `resident = false` 和「没有这个字段」在语义上**完全等价**
        // （`#[serde(default)]` 就是 false）。所以删键既不丢信息，
        // 又让"没配过"的配置文件保持原样。
        //
        // 这和 `group_target`/`fallback` 用 `write_opt_str` 是同一个思路：
        // 没值时不要留一个空壳。
        if form.resident {
            write_bool(root, "resident", true);
        } else {
            root.remove("resident");
        }
        // inject_mode 与跟随方式同一套路：默认 "standard" 且原文没有这个键时不补写，
        // 守住「打开不改点保存逐字节不变」；显式写过或改成 reflective 时才落键。
        write_str_if_nondefault_or_present(root, "inject_mode", &form.inject_mode, "standard");
    }

    match &form.llm {
        None => {
            // 删掉整个 [llm] 段 = 纯规则模式。
            // [llm.quota] 是它的子表，一起消失是正确语义
            // （BotConfig.llm 为 None 时压根不读配额）。
            doc.as_table_mut().remove("llm");
        }
        Some(llm) => {
            let root = doc.as_table_mut();
            // entry() 而不是 insert()：已经存在就拿到可变的 Table 原地改，
            // 这样 [llm] 上方那段解释性注释不会被丢掉。
            let item = root.entry("llm").or_insert_with(|| {
                let mut t = Table::new();
                // 新表不能是 implicit，否则输出里不会有 [llm] 这一行
                t.set_implicit(false);
                Item::Table(t)
            });
            if let Some(t) = item.as_table_mut() {
                write_llm(t, llm);
            }
        }
    }
    // 订阅套餐已废弃：旧文件若带 [[model_subscriptions]]，保存时一并清除，避免后端 deny_unknown_fields 拒读。
    doc.as_table_mut().remove("model_subscriptions");

    Ok(doc.to_string())
}

fn write_llm(t: &mut Table, llm: &LlmForm) {
    write_bool(t, "enabled", llm.enabled);
    write_str(t, "base_url", &llm.base_url);
    write_str(t, "api_key", &llm.api_key);
    write_str(t, "model", &llm.model);
    write_int(t, "max_tokens", llm.max_tokens as i64);
    write_float(t, "temperature", llm.temperature);
    write_opt_float(t, "top_p", llm.top_p);
    write_opt_float(t, "presence_penalty", llm.presence_penalty);
    write_opt_float(t, "price_input", llm.price_input);
    write_opt_float(t, "price_cache_hit", llm.price_cache_hit);
    write_opt_float(t, "price_output", llm.price_output);
    if llm.billing_mode != "metered" || t.contains_key("billing_mode") {
        if llm.billing_mode == "metered" && t.get("billing_mode").is_none() {
            // 已是默认且无键：不写
        } else if llm.billing_mode == "metered" {
            t.remove("billing_mode");
        } else {
            write_str(t, "billing_mode", &llm.billing_mode);
        }
    }
    t.remove("subscription_plan");
    write_int(t, "timeout_secs", llm.timeout_secs as i64);
    write_int_if_nondefault_or_present(
        t,
        "context_tokens",
        llm.context_tokens as i64,
        LlmForm::default().context_tokens as i64,
    );
    write_int_if_nondefault_or_present(
        t,
        "context_recent",
        llm.context_recent as i64,
        LlmForm::default().context_recent as i64,
    );
    write_int_if_nondefault_or_present(
        t,
        "max_reply_chars",
        llm.max_reply_chars as i64,
        LlmForm::default().max_reply_chars as i64,
    );
    if !llm.persona_extra.trim().is_empty() || t.contains_key("persona_extra") {
        if llm.persona_extra.trim().is_empty() {
            t.remove("persona_extra");
        } else {
            write_str(t, "persona_extra", &llm.persona_extra);
        }
    }
    write_str(t, "system_prompt", &llm.system_prompt);

    // 放在 quota 子表之前写：新建的 [[llm.fallback_models]] 在文档顺序上紧跟 [llm] 主体，
    // 即使排在已有 [llm.quota] 后面也有完整表头、不会串进 quota。
    write_fallback_models(t, &llm.fallback_models);

    let item = t.entry("quota").or_insert_with(|| {
        let mut q = Table::new();
        q.set_implicit(false);
        Item::Table(q)
    });
    if let Some(q) = item.as_table_mut() {
        write_bool(q, "enabled", llm.quota.enabled);
        write_int(q, "calls_per_hour", llm.quota.calls_per_hour as i64);
        write_int(q, "calls_per_day", llm.quota.calls_per_day as i64);
        write_float(q, "daily_cost", llm.quota.daily_cost);
    }
}

fn write_fallback_models(t: &mut Table, want: &[FallbackModelForm]) -> bool {
    // 未改动直接跳过：保住每个 [[llm.fallback_models]] 里的注释、键顺序与排版。
    // 例外：旧文件残留已删除的 subscription_plan 键时必须重写，否则 noop 会把它留下来。
    let has_removed_plan_key = t
        .get("fallback_models")
        .and_then(Item::as_array_of_tables)
        .is_some_and(|aot| aot.iter().any(|tb| tb.contains_key("subscription_plan")));
    if !has_removed_plan_key && read_fallback_models(t) == want {
        return false;
    }
    if want.is_empty() {
        return t.remove("fallback_models").is_some();
    }
    let mut aot = ArrayOfTables::new();
    for m in want {
        let mut tb = Table::new();
        // 不过滤空 model：用户刚点「添加备选模型」还没输完名字时不能把行吞掉，
        // 空模型名由后端 validate 给出明确报错。
        tb["model"] = toml_edit::value(m.model.as_str());
        if !m.base_url.is_empty() {
            tb["base_url"] = toml_edit::value(m.base_url.as_str());
        }
        if !m.api_key.is_empty() {
            tb["api_key"] = toml_edit::value(m.api_key.as_str());
        }
        if m.timeout_secs > 0 {
            tb["timeout_secs"] = toml_edit::value(m.timeout_secs as i64);
        }
        if let Some(v) = m.price_input {
            tb["price_input"] = toml_edit::value(v);
        }
        if let Some(v) = m.price_cache_hit {
            tb["price_cache_hit"] = toml_edit::value(v);
        }
        if let Some(v) = m.price_output {
            tb["price_output"] = toml_edit::value(v);
        }
        if m.billing_mode != "metered" {
            tb["billing_mode"] = toml_edit::value(m.billing_mode.as_str());
        }
        aot.push(tb);
    }
    t["fallback_models"] = Item::ArrayOfTables(aot);
    true
}

fn write_opt_float(t: &mut Table, key: &str, want: Option<f64>) -> bool {
    match want {
        None => {
            if t.contains_key(key) {
                t.remove(key);
                true
            } else {
                false
            }
        }
        Some(v) => write_float(t, key, v),
    }
}

fn ensure_sub_table<'a>(root: &'a mut Table, key: &str) -> Option<&'a mut Table> {
    if root.get(key).and_then(Item::as_table).is_none() {
        let mut t = Table::new();
        t.set_implicit(false);
        root[key] = Item::Table(t);
    }
    root.get_mut(key).and_then(Item::as_table_mut)
}

fn write_active_reply(root: &mut Table, want: &ActiveReplyForm) {
    let has_table = root.get("active_reply").and_then(Item::as_table).is_some();
    if !has_table && *want == ActiveReplyForm::default() {
        return;
    }
    let d = ActiveReplyForm::default();
    // 新建表时写全各键方便用户在原文里看懂；已有表只补非默认值或原本就有的键，
    // 避免用户只写了 `enable = true` 时保存一次多出五六行默认配置。
    let force = !has_table;
    let Some(t) = ensure_sub_table(root, "active_reply") else {
        return;
    };
    if force || want.enable != d.enable || t.contains_key("enable") {
        write_bool(t, "enable", want.enable);
    }
    write_float_default(t, "probability", want.probability, d.probability, force);
    if force || want.interest_keywords != d.interest_keywords || t.contains_key("interest_keywords")
    {
        write_nonempty_str_array(t, "interest_keywords", &want.interest_keywords);
    }
    write_float_default(
        t,
        "interest_probability",
        want.interest_probability,
        d.interest_probability,
        force,
    );
    if force || want.cooldown_secs != d.cooldown_secs || t.contains_key("cooldown_secs") {
        write_int(t, "cooldown_secs", want.cooldown_secs as i64);
    }
    if force || want.hourly_limit != d.hourly_limit || t.contains_key("hourly_limit") {
        write_int(t, "hourly_limit", want.hourly_limit as i64);
    }
}

fn write_segmented_reply(root: &mut Table, want: &SegmentedReplyForm) {
    let has_table = root
        .get("segmented_reply")
        .and_then(Item::as_table)
        .is_some();
    if !has_table && *want == SegmentedReplyForm::default() {
        return;
    }
    let d = SegmentedReplyForm::default();
    let force = !has_table;
    let Some(t) = ensure_sub_table(root, "segmented_reply") else {
        return;
    };
    if force || want.enable != d.enable || t.contains_key("enable") {
        write_bool(t, "enable", want.enable);
    }
    if force || want.split_words != d.split_words || t.contains_key("split_words") {
        // 不能用「空就删键」：显式 `split_words = []` 与缺省（默认 ||、｜｜）含义不同，
        // 必须原样写数组，否则用户清空分隔词后保存反而恢复成了默认分隔词。
        write_str_array_explicit(t, "split_words", &want.split_words);
    }
    if force || want.only_llm != d.only_llm || t.contains_key("only_llm") {
        write_bool(t, "only_llm", want.only_llm);
    }
    if force || want.max_segments != d.max_segments || t.contains_key("max_segments") {
        write_int(t, "max_segments", want.max_segments as i64);
    }
    if force || want.min_chars != d.min_chars || t.contains_key("min_chars") {
        write_int(t, "min_chars", want.min_chars as i64);
    }
    if force || want.max_split_chars != d.max_split_chars || t.contains_key("max_split_chars") {
        write_int(t, "max_split_chars", want.max_split_chars as i64);
    }
    if force || want.interval_mode != d.interval_mode || t.contains_key("interval_mode") {
        write_str(t, "interval_mode", &want.interval_mode);
    }
    if force || want.interval_ms_min != d.interval_ms_min || t.contains_key("interval_ms_min") {
        write_int(t, "interval_ms_min", want.interval_ms_min as i64);
    }
    if force || want.interval_ms_max != d.interval_ms_max || t.contains_key("interval_ms_max") {
        write_int(t, "interval_ms_max", want.interval_ms_max as i64);
    }
}

fn write_bool_if_nondefault_or_present(t: &mut Table, key: &str, want: bool, default: bool) {
    if want != default || t.contains_key(key) {
        write_bool(t, key, want);
    }
}

fn write_multimodal(root: &mut Table, want: &MultimodalForm) {
    let has_table = root.get("multimodal").and_then(Item::as_table).is_some();
    if !has_table && want == &MultimodalForm::default() {
        return;
    }
    let Some(t) = ensure_sub_table(root, "multimodal") else {
        return;
    };
    let d = MultimodalForm::default();
    write_bool_if_nondefault_or_present(t, "enable", want.enable, d.enable);
    write_bool_if_nondefault_or_present(
        t,
        "trigger_on_image",
        want.trigger_on_image,
        d.trigger_on_image,
    );
    if want.max_images_per_turn != d.max_images_per_turn || t.contains_key("max_images_per_turn") {
        write_int(t, "max_images_per_turn", want.max_images_per_turn as i64);
    }
    if want.max_image_edge != d.max_image_edge || t.contains_key("max_image_edge") {
        write_int(t, "max_image_edge", want.max_image_edge as i64);
    }
    if want.jpeg_quality != d.jpeg_quality || t.contains_key("jpeg_quality") {
        write_int(t, "jpeg_quality", want.jpeg_quality as i64);
    }
    write_bool_if_nondefault_or_present(
        t,
        "include_recent_images",
        want.include_recent_images,
        d.include_recent_images,
    );
    if !want.image_only_prompt.trim().is_empty() || t.contains_key("image_only_prompt") {
        write_str(t, "image_only_prompt", &want.image_only_prompt);
    }
    write_bool_if_nondefault_or_present(
        t,
        "vision_fallback_text_only",
        want.vision_fallback_text_only,
        d.vision_fallback_text_only,
    );
}

fn write_agent(root: &mut Table, want: &AgentForm) {
    let has_table = root.get("agent").and_then(Item::as_table).is_some();
    if !has_table && want == &AgentForm::default() {
        return;
    }
    let Some(t) = ensure_sub_table(root, "agent") else {
        return;
    };
    let d = AgentForm::default();
    write_bool_if_nondefault_or_present(t, "enabled", want.enabled, d.enabled);
    if want.max_steps != d.max_steps || t.contains_key("max_steps") {
        write_int(t, "max_steps", want.max_steps as i64);
    }
    if want.max_tool_calls_per_turn != d.max_tool_calls_per_turn
        || t.contains_key("max_tool_calls_per_turn")
    {
        write_int(
            t,
            "max_tool_calls_per_turn",
            want.max_tool_calls_per_turn as i64,
        );
    }
    write_bool_if_nondefault_or_present(
        t,
        "allow_memory_write",
        want.allow_memory_write,
        d.allow_memory_write,
    );
    write_bool_if_nondefault_or_present(
        t,
        "allow_mood_adjust",
        want.allow_mood_adjust,
        d.allow_mood_adjust,
    );
    write_bool_if_nondefault_or_present(
        t,
        "allow_history_search",
        want.allow_history_search,
        d.allow_history_search,
    );
    write_bool_if_nondefault_or_present(
        t,
        "allow_group_info",
        want.allow_group_info,
        d.allow_group_info,
    );
    write_bool_if_nondefault_or_present(t, "allow_moments", want.allow_moments, d.allow_moments);
    write_bool_if_nondefault_or_present(
        t,
        "allow_favorites",
        want.allow_favorites,
        d.allow_favorites,
    );
    if want.tool_result_max_chars != d.tool_result_max_chars
        || t.contains_key("tool_result_max_chars")
    {
        write_int(
            t,
            "tool_result_max_chars",
            want.tool_result_max_chars as i64,
        );
    }
}

fn write_safety(root: &mut Table, want: &SafetyForm) {
    let has_table = root.get("safety").and_then(Item::as_table).is_some();
    let any_nonempty = [
        &want.input_block_words,
        &want.output_block_words,
        &want.output_block_regex,
    ]
    .iter()
    .any(|list| list.iter().any(|s| !s.trim().is_empty()));
    if !has_table && !any_nonempty {
        return;
    }
    let Some(t) = ensure_sub_table(root, "safety") else {
        return;
    };
    write_nonempty_str_array(t, "input_block_words", &want.input_block_words);
    write_nonempty_str_array(t, "output_block_words", &want.output_block_words);
    write_nonempty_str_array(t, "output_block_regex", &want.output_block_regex);
}

fn write_personas(root: &mut Table, want: &[PersonaPresetForm]) {
    if want.is_empty() {
        // 只在原文确实是表时删整表：若同名键是用户手写的字符串等非表值，
        // read_personas 本来就读出空 Vec，这里删了就是误删未编辑的数据。
        if root.get("personas").and_then(Item::as_table).is_some() {
            root.remove("personas");
        }
        return;
    }

    let active: Vec<&PersonaPresetForm> =
        want.iter().filter(|p| !p.name.trim().is_empty()).collect();
    // 预设名暂时为空（刚点新增还没打字）时不动原文，避免删表重建丢掉多行字符串写法。
    if active.is_empty() {
        return;
    }

    if root.get("personas").and_then(Item::as_table).is_none() {
        let mut parent = Table::new();
        // 父表 implicit：只输出 [personas."名字"] 子表头，不额外冒出一行空 [personas]。
        parent.set_implicit(true);
        root["personas"] = Item::Table(parent);
    }

    let wanted_keys: BTreeSet<String> = active.iter().map(|p| p.name.clone()).collect();
    let stale: Vec<String> = root
        .get("personas")
        .and_then(Item::as_table)
        .map(|pt| {
            pt.iter()
                .filter(|(k, v)| v.as_table().is_some() && !wanted_keys.contains(*k))
                .map(|(k, _)| k.to_string())
                .collect()
        })
        .unwrap_or_default();

    let Some(pt) = root.get_mut("personas").and_then(Item::as_table_mut) else {
        return;
    };
    // 只删用户在表单里删掉的子表；保留的子表原地改字段，注释与 """ 排版全部留下。
    for k in stale {
        pt.remove(&k);
    }
    for p in active {
        let item = pt.entry(p.name.as_str()).or_insert_with(|| {
            let mut sub = Table::new();
            sub.set_implicit(false);
            Item::Table(sub)
        });
        if !item.is_table() {
            let mut sub = Table::new();
            sub.set_implicit(false);
            *item = Item::Table(sub);
        }
        let Some(sub) = item.as_table_mut() else {
            continue;
        };
        // 缺省空串且原文没这个键时不主动塞一行 `system_prompt = ""`；
        // 原文已有键则保留该键（用户清空内容时写成 `""`），避免误删行尾注释。
        if !p.system_prompt.is_empty() || sub.contains_key("system_prompt") {
            write_str(sub, "system_prompt", &p.system_prompt);
        }
        if !p.persona_extra.is_empty() || sub.contains_key("persona_extra") {
            write_str(sub, "persona_extra", &p.persona_extra);
        }
    }
}

fn write_float_default(t: &mut Table, key: &str, want: f64, default: f64, force: bool) {
    if force || (want - default).abs() >= 1e-4 || t.contains_key(key) {
        write_float(t, key, want);
    }
}

// 这一组 setter 的公共模式：**值没变就一个字节都不碰**。
// 返回 bool 是为了测试能断言「确实跳过了」，业务上不需要。

fn write_str(t: &mut Table, key: &str, want: &str) -> bool {
    if read_str(t, key).as_deref() == Some(want) {
        return false;
    }
    t[key] = toml_edit::value(want);
    true
}

fn write_str_if_nondefault_or_present(t: &mut Table, key: &str, want: &str, default: &str) {
    if want != default || t.contains_key(key) {
        write_str(t, key, want);
    }
}

/// 写「不允许空字符串」的字符串列表（管理员、唤醒前缀、兴趣词、屏蔽词）。
///
/// 与 `write_opt_str_array` 不同，这里在真正写盘时过滤空白行、保留原字符串内容（不 trim 词本身）：
/// 空前缀会匹配每一条消息，空屏蔽词会屏蔽所有消息/回复。同时先用原始 `want` 与原文比较，
/// 保证未改动时即使原文字符串首尾带空格或数组是多行排版也一个字节不动。
fn write_nonempty_str_array(t: &mut Table, key: &str, want: &[String]) -> bool {
    if read_str_array(t, key) == want {
        return false;
    }
    let cleaned: Vec<String> = want
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect();
    if cleaned.is_empty() {
        return t.remove(key).is_some();
    }
    write_str_array(t, key, &cleaned)
}

fn write_opt_str(t: &mut Table, key: &str, want: Option<&str>) -> bool {
    match want {
        None => {
            if t.get(key).is_none() {
                return false;
            }
            t.remove(key);
            true
        }
        Some(v) => write_str(t, key, v),
    }
}

fn write_bool(t: &mut Table, key: &str, want: bool) -> bool {
    if read_bool(t, key) == Some(want) {
        return false;
    }
    // 整体替换 Item 会把 `true  # 说明` 的行尾注释与间距 decor 一起冲掉；
    // 值切换时沿用旧 Value 的 decor，用户写在这一行上的注释不会因点复选框而消失。
    let old_decor = t
        .get(key)
        .and_then(Item::as_value)
        .map(|v| v.decor().clone());
    let mut val = toml_edit::Value::from(want);
    if let Some(d) = old_decor {
        *val.decor_mut() = d;
    }
    t[key] = toml_edit::Item::Value(val);
    true
}

fn write_int(t: &mut Table, key: &str, want: i64) -> bool {
    if read_int(t, key) == Some(want) {
        return false;
    }
    t[key] = toml_edit::value(want);
    true
}

fn write_bool_if_true_or_present(t: &mut Table, key: &str, want: bool) {
    if want {
        write_bool(t, key, true);
    } else if t.contains_key(key) {
        write_bool(t, key, false);
    }
}

fn write_int_if_nonzero_or_present(t: &mut Table, key: &str, want: i64) {
    if want > 0 || t.contains_key(key) {
        write_int(t, key, want);
    }
}

fn write_int_if_nondefault_or_present(t: &mut Table, key: &str, want: i64, default: i64) {
    if (!t.contains_key(key) && want != default) || t.contains_key(key) {
        write_int(t, key, want);
    }
}

fn write_opt_str_array(t: &mut Table, key: &str, want: &[String]) {
    let cleaned: Vec<String> = want
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if cleaned.is_empty() {
        if !want.is_empty() && t.contains_key(key) {
            write_str_array(t, key, want);
        } else if t.contains_key(key) {
            t.remove(key);
        }
        return;
    }
    write_str_array(t, key, want);
}

fn write_float(t: &mut Table, key: &str, want: f64) -> bool {
    // 浮点比较必须有容差：表单里是 f64，文件里可能写的 0.85；
    // temperature / top_p / presence_penalty 在 bot 侧是 f32，经过一次
    // f32 -> f64 往返会变成 0.8500000238418579。给 1e-4 容差兜住，
    // 原文已有干净的 0.15 / 0.85 就不重写。
    if let Some(cur) = read_float(t, key) {
        if (cur - want).abs() < 1e-4 {
            return false;
        }
    }
    // 真要写入时也只保留 4 位小数，避免滑条步进累加出 0.30000000000000004 之类的尾巴。
    let clean = (want * 10_000.0).round() / 10_000.0;
    t[key] = toml_edit::value(clean);
    true
}

fn write_str_array(t: &mut Table, key: &str, want: &[String]) -> bool {
    if read_str_array(t, key) == want {
        return false;
    }
    let mut arr = Array::new();
    for s in want {
        arr.push(s.as_str());
    }
    t[key] = toml_edit::value(arr);
    true
}

/// 与 `write_str_array` 的差别在「键不存在」时：`read_str_array` 对缺键也返回 `[]`，
/// 但 `split_words` 缺省值非空（`["||", "｜｜"]`），显式写 `[]` 与缺键语义不同，不能跳过。
fn write_str_array_explicit(t: &mut Table, key: &str, want: &[String]) -> bool {
    if t.contains_key(key) && read_str_array(t, key) == want {
        return false;
    }
    let mut arr = Array::new();
    for s in want {
        arr.push(s.as_str());
    }
    t[key] = toml_edit::value(arr);
    true
}

fn write_rules(t: &mut Table, key: &str, want: &[Rule]) -> bool {
    if read_rules(t, key) == want {
        return false;
    }

    // 空表要整个删掉，而不是留一个空的 [keywords]。
    // 留空表的话 BotConfig 会解析成 keywords: {}，语义上等价，
    // 但 validate() 里「一条规则都没有」的判断会因此看起来像配了规则，
    // 报错信息会指错地方。
    if want.is_empty() {
        t.remove(key);
        return true;
    }

    let item = t.entry(key).or_insert_with(|| {
        let mut tb = Table::new();
        tb.set_implicit(false);
        Item::Table(tb)
    });
    let Some(tb) = item.as_table_mut() else {
        // 原来是个非表的值（用户写成了数组），直接覆盖
        let mut tb = Table::new();
        tb.set_implicit(false);
        for r in want {
            tb[&r.key] = toml_edit::value(r.reply.as_str());
        }
        t[key] = Item::Table(tb);
        return true;
    };
    // clear() 保留 table 自身的 decor（也就是 [keywords] 那行上方/右侧的注释），
    // 只清空键。
    tb.clear();
    for r in want {
        // toml_edit::value() 返回的是 Item（已经包装好），不是 Value。
        tb[&r.key] = toml_edit::value(r.reply.as_str());
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 贴近真实 bot-config.toml 的样本（含注释、多行字符串、浮点）。
    ///
    /// # 为什么要跟真实文件同步
    ///
    /// 这份样本是「改一个字段只影响一个字段」「注释不能丢」这些不变式的
    /// 唯一测试载体。它和真实的 bot-config.toml 差太远时，
    /// 测的是样本而不是真实配置 —— 真实文件里有的坑（比如多行字符串
    /// 被压成单行）就测不出来。
    ///
    /// 所以：真实配置换了人设、加了字段，这里也要跟。
    const SAMPLE: &str = r##"# 阿宁人设（活人版预设）
    # 两种模式：纯规则 / 智能回复

targets = ["wxid_demopeer"]
allow = ["wxid_demopeer"]
reply_in_group = false

# 兜底：LLM 没启用时才用
fallback = "没听明白 你再说一遍？"

[llm]
enabled = true
base_url = "http://example.com/v1"
api_key = "${WXLINK_LLM_KEY}"
model = "deepseek-v4.1-flash"
max_tokens = 300
temperature = 0.85
timeout_secs = 30
context_tokens = 150000
context_recent = 8
system_prompt = """
你是一条名叫"阿宁"的助手。

说话方式：
- 短：1~2 句话
"""

[llm.quota]
enabled = true
calls_per_hour = 30
calls_per_day = 200
daily_cost = 5.0

[keywords]
"在吗" = "在的～"
"你好" = "你好呀！"

[contains]
"拜拜" = "拜拜～"
"##;

    #[test]
    fn parses_all_fields() {
        let f = from_toml(SAMPLE).expect("样本必须能解析");
        assert_eq!(f.targets, vec!["wxid_demopeer".to_string()]);
        assert_eq!(f.allow.len(), 1);
        assert!(!f.reply_in_group);
        assert_eq!(f.fallback.as_deref(), Some("没听明白 你再说一遍？"));
        assert!(f.group_target.is_none(), "没写就是 None");

        let llm = f.llm.as_ref().expect("[llm] 段必须被识别");
        assert!(llm.enabled);
        assert_eq!(llm.model, "deepseek-v4.1-flash");
        assert_eq!(llm.max_tokens, 300);
        assert_eq!(llm.temperature, 0.85);
        assert_eq!(llm.timeout_secs, 30);
        assert!(llm.system_prompt.contains("阿宁"), "多行字符串要完整读出来");
        assert!(
            llm.api_key.starts_with("${"),
            "环境变量占位符要原样保留，不能展开"
        );
        assert_eq!(llm.quota.calls_per_hour, 30);
        assert_eq!(llm.quota.daily_cost, 5.0);
    }

    #[test]
    fn keeps_rule_order_from_file() {
        // 顺序必须和文件里一致。排序会打断用户按语义分组写的排版。
        let f = from_toml(SAMPLE).unwrap();
        assert_eq!(f.keywords[0].key, "在吗");
        assert_eq!(f.keywords[1].key, "你好");
        assert_eq!(f.contains[0].key, "拜拜");
    }

    #[test]
    fn apply_is_noop_on_unchanged_config() {
        // ★ 最重要的一条。用户打开界面、什么都没改、点保存，
        // 文件必须一个字节都不变 —— 注释、多行字符串、空行全部原样。
        let f = from_toml(SAMPLE).unwrap();
        let out = apply(&f, SAMPLE).unwrap();
        assert_eq!(out, SAMPLE, "未改动的配置重新投影必须完全相同");
    }

    #[test]
    fn apply_preserves_comments_and_multiline_strings_when_editing() {
        let mut f = from_toml(SAMPLE).unwrap();
        f.targets = vec!["wxid_new".into()];
        let out = apply(&f, SAMPLE).unwrap();

        assert!(out.contains("# 阿宁人设"), "文件头注释不能丢");
        assert!(out.contains("# 兜底：LLM 没启用时才用"), "键上方注释不能丢");
        assert!(out.contains("你是一条名叫"), "多行字符串内容要还在");
        assert!(
            out.contains("system_prompt = \"\"\""),
            "多行字符串写法要保留，不能压成单行"
        );
        assert!(out.contains("wxid_new"), "改动要生效");
    }

    #[test]
    fn removing_llm_section_drops_quota_too() {
        let mut f = from_toml(SAMPLE).unwrap();
        f.llm = None;
        let out = apply(&f, SAMPLE).unwrap();
        assert!(!out.contains("[llm]"), "切成纯规则模式后不该留 [llm]");
        assert!(!out.contains("quota"), "[llm.quota] 是子表，必须一起消失");
        assert!(out.contains("[keywords]"));
        assert!(from_toml(&out).unwrap().llm.is_none());
    }

    #[test]
    fn enabling_llm_creates_section_with_quota() {
        let mut f = from_toml(SAMPLE).unwrap();
        f.llm = None;
        let text = apply(&f, SAMPLE).unwrap();
        let mut f2 = from_toml(&text).unwrap();
        assert!(f2.llm.is_none());
        f2.llm = Some(LlmForm::default());
        let text2 = apply(&f2, &text).unwrap();
        let f3 = from_toml(&text2).unwrap();
        let llm = f3.llm.expect("[llm] 段应当被建出来");
        assert_eq!(llm.quota.calls_per_hour, 30, "默认配额要一起写进去");
    }

    #[test]
    fn inject_mode_defaults_to_standard_and_roundtrips_without_polluting_clean_toml() {
        // 原文没有 inject_mode：默认 standard，未改动保存逐字节不变
        let mut f = from_toml(SAMPLE).unwrap();
        assert_eq!(f.inject_mode, "standard");
        assert_eq!(apply(&f, SAMPLE).unwrap(), SAMPLE);

        // 改成 reflective：落顶层键、在第一个 [段] 之前，读回仍是 reflective
        f.inject_mode = "reflective".into();
        let out = apply(&f, SAMPLE).unwrap();
        assert!(out.contains("inject_mode = \"reflective\""), "{out}");
        let first_header = out
            .lines()
            .position(|l| l.trim_start().starts_with('['))
            .unwrap_or(usize::MAX);
        let pos = out
            .lines()
            .position(|l| l.starts_with("inject_mode ="))
            .expect("要写出顶层 inject_mode");
        assert!(
            pos < first_header,
            "inject_mode 必须写在第一个段之前:\n{out}"
        );
        assert_eq!(from_toml(&out).unwrap().inject_mode, "reflective");

        // 改回 standard：原文显式写过这个键，保留为 standard（不删用户写的键）
        let mut back = from_toml(&out).unwrap();
        back.inject_mode = "standard".into();
        let out2 = apply(&back, &out).unwrap();
        assert!(out2.contains("inject_mode = \"standard\""), "{out2}");
        assert_eq!(from_toml(&out2).unwrap().inject_mode, "standard");

        // 未改动时带 inject_mode 的原文重新投影也逐字节不变
        let f3 = from_toml(&out).unwrap();
        assert_eq!(apply(&f3, &out).unwrap(), out);
    }

    #[test]
    fn editing_rules_roundtrips() {
        let mut f = from_toml(SAMPLE).unwrap();
        f.keywords.push(Rule {
            key: "新增".into(),
            reply: "新回复".into(),
        });
        let out = apply(&f, SAMPLE).unwrap();
        let back = from_toml(&out).unwrap();
        assert_eq!(back.keywords, f.keywords, "写出去再读回来必须一致");
        assert!(out.contains("[keywords]"), "表头要保留");
    }

    #[test]
    fn clearing_rules_removes_the_table() {
        let mut f = from_toml(SAMPLE).unwrap();
        f.keywords.clear();
        let out = apply(&f, SAMPLE).unwrap();
        assert!(
            !out.contains("[keywords]"),
            "空规则表要整段删掉，不能留空表"
        );
        assert!(out.contains("[contains]"), "别的表不能受影响");
    }

    /// 老配置里的 `history_turns` 不该让 GUI 报错，也不该被删掉。
    ///
    /// # 为什么留着而不是删掉
    ///
    /// 用户手写的配置里有这一项（以前是有效配置）。现在它不再生效，
    /// 但**删掉用户手写的东西**比留着更糟 —— 他可能还想知道以前配过什么。
    /// 保留原样，只当它不存在。
    #[test]
    fn legacy_history_turns_is_tolerated_and_preserved() {
        let text = "[llm]\nhistory_turns = 6\ncontext_tokens = 20000\n";
        let f = from_toml(text).expect("老配置必须能读");
        assert_eq!(f.llm.as_ref().unwrap().context_tokens, 20_000);

        let out = apply(&f, text).unwrap();
        assert!(
            out.contains("history_turns = 6"),
            "不认识的旧键要原样保留，不能替用户删数据: {out}"
        );
    }

    /// 跨 crate 共享契约：GUI 读写含 `history_turns` 的旧配置后，
    /// `history_turns = 6` 与白名单等关键字段都不能丢（engine 端 `parse_host` 依赖这一点）。
    #[test]
    fn shared_legacy_history_turns_fixture_survives_gui_apply() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../wxlink-assistant/tests/fixtures/legacy_history_turns.toml"
        );
        let text = std::fs::read_to_string(path).expect("共享 fixture 必须存在且可读");
        let f = from_toml(&text).expect("GUI 必须能读取共享 fixture");

        assert_eq!(
            f.targets,
            vec![
                "wxid_synthetic_peer".to_string(),
                "syntheticgroup01@chatroom".to_string(),
            ]
        );
        assert_eq!(f.allow, f.targets, "fixture 的白名单应与监控目标一致");
        assert_eq!(f.fallback.as_deref(), Some("稍后回复你"));
        let llm = f.llm.as_ref().expect("fixture 必须含 [llm]");
        assert!(!llm.enabled);
        assert_eq!(llm.base_url, "http://127.0.0.1:3000/v1");
        assert_eq!(llm.context_tokens, 20_000);
        assert_eq!(llm.context_recent, 8);

        // 1) 不改表单直接 apply：未改字段与未知/遗留键都必须原样保留。
        let out = apply(&f, &text).unwrap();
        assert!(
            out.contains("history_turns = 6"),
            "history_turns 必须原样保留: {out}"
        );
        let doc: DocumentMut = out.parse().expect("apply 输出必须是合法 TOML");
        assert_eq!(doc["llm"]["history_turns"].as_integer(), Some(6));
        assert_eq!(
            doc["draft_mode"].as_bool(),
            Some(true),
            "draft_mode 键不能丢"
        );
        assert_eq!(
            doc["llm"]["context_tokens"].as_integer(),
            Some(20_000),
            "context_tokens 不能丢"
        );
        assert_eq!(
            doc["llm"]["system_prompt"].as_str(),
            Some("你是测试助手"),
            "system_prompt 不能丢"
        );
        assert_eq!(
            doc["keywords"]["在吗"].as_str(),
            Some("在的"),
            "keywords 规则不能丢"
        );
        let back = from_toml(&out).expect("写回后必须还能读回");
        assert_eq!(back.targets, f.targets);
        assert_eq!(back.allow, f.allow);

        // 2) 模拟用户在 GUI 里改了上下文长度再保存：history_turns 与白名单照样保留。
        let mut edited = f.clone();
        edited.llm.as_mut().unwrap().context_tokens = 30_000;
        let out2 = apply(&edited, &text).unwrap();
        let doc2: DocumentMut = out2.parse().expect("编辑后输出必须是合法 TOML");
        assert_eq!(doc2["llm"]["history_turns"].as_integer(), Some(6));
        assert_eq!(doc2["llm"]["context_tokens"].as_integer(), Some(30_000));
        let back2 = from_toml(&out2).unwrap();
        assert_eq!(back2.allow, f.allow, "改其它字段绝不能碰白名单");
    }

    #[test]
    fn float_temperature_keeps_clean_representation() {
        let mut f = from_toml(SAMPLE).unwrap();
        f.llm.as_mut().unwrap().temperature = 0.85;
        f.targets = vec!["x".into()];
        let out = apply(&f, SAMPLE).unwrap();
        assert!(out.contains("temperature = 0.85"), "浮点要干净: {out}");
        assert!(!out.contains("0.850000"), "不能出现 f32->f64 的尾巴");
    }

    #[test]
    fn integer_temperature_is_read_as_float() {
        // 用户写成 temperature = 1（整数）时不能静默回落成默认 0.85
        let f = from_toml("[llm]\ntemperature = 1\n").unwrap();
        assert_eq!(f.llm.unwrap().temperature, 1.0);
    }

    #[test]
    fn unknown_keys_survive_editing() {
        // 未来版本加的字段，老 GUI 不认识但不能删掉用户的配置
        let text =
            "targets = [\"a\"]\nfuture_flag = 42\n\n[llm]\nenabled = true\n[nonsense]\nx = 1\n";
        let mut f = from_toml(text).unwrap();
        f.targets = vec!["b".into()];
        let out = apply(&f, text).unwrap();
        assert!(out.contains("future_flag = 42"), "不认识的顶层键要保留");
        assert!(out.contains("[nonsense]"), "不认识的表要保留");
    }

    #[test]
    fn empty_file_gets_a_usable_default() {
        let f = from_toml("").expect("空文件不是语法错误");
        assert!(f.targets.is_empty());
        assert!(f.llm.is_none());
        assert!(f.keywords.is_empty());
    }

    #[test]
    fn broken_toml_is_reported() {
        let err = from_toml("targets = [\n").unwrap_err();
        assert!(err.contains("TOML"), "错误要说清是什么问题: {err}");
    }

    /// 上下文上限必须在读入时就夹住 —— 手写 500000 也不能生效。
    #[test]
    fn context_tokens_is_clamped_on_read() {
        let f = from_toml("[llm]\ncontext_tokens = 500000\n").unwrap();
        assert_eq!(
            f.llm.unwrap().context_tokens,
            MAX_CONTEXT_TOKENS,
            "超过 15 万必须夹回 15 万"
        );

        let f = from_toml("[llm]\ncontext_tokens = 20000\n").unwrap();
        assert_eq!(f.llm.unwrap().context_tokens, 20_000, "调小是允许的");
    }

    /// 老文件没有这两个键时用默认值，且**不能**被 apply 写进去。
    #[test]
    fn missing_context_keys_are_not_injected() {
        let text = "[llm]\nhistory_turns = 6\n";
        let f = from_toml(text).unwrap();
        let out = apply(&f, text).unwrap();
        assert!(
            !out.contains("context_tokens"),
            "用户没配过上下文，保存时不该凭空多出这一项: {out}"
        );
        assert!(!out.contains("context_recent"), "{out}");
    }

    /// 用户**改了**上下文设置时要写进文件。
    #[test]
    fn editing_context_tokens_writes_it() {
        let text = "[llm]\nhistory_turns = 6\n";
        let mut f = from_toml(text).unwrap();
        f.llm.as_mut().unwrap().context_tokens = 30_000;
        let out = apply(&f, text).unwrap();
        assert!(out.contains("context_tokens = 30000"), "{out}");
        assert_eq!(from_toml(&out).unwrap().llm.unwrap().context_tokens, 30_000);
    }

    #[test]
    fn group_target_can_be_added_and_removed() {
        let mut f = from_toml(SAMPLE).unwrap();
        f.group_target = Some("123@chatroom".into());
        let out = apply(&f, SAMPLE).unwrap();
        assert!(out.contains("group_target = \"123@chatroom\""));
        assert_eq!(
            from_toml(&out).unwrap().group_target.as_deref(),
            Some("123@chatroom")
        );

        f.group_target = None;
        let out2 = apply(&f, &out).unwrap();
        assert!(!out2.contains("group_target"), "清空后要整键删掉");
        assert!(from_toml(&out2).unwrap().group_target.is_none());
    }

    #[test]
    fn bot_control_and_persona_fields_roundtrip_without_polluting_clean_toml() {
        let mut f = from_toml(SAMPLE).unwrap();
        assert_eq!(apply(&f, SAMPLE).unwrap(), SAMPLE);

        f.reply_in_group_on_name = true;
        f.group_cooldown_secs = 20;
        f.human_takeover_secs = 120;
        f.ignore_senders = vec!["wxid_robot".into()];
        f.fallbacks = vec!["再说一遍".into(), "没听清".into()];
        if let Some(llm) = f.llm.as_mut() {
            llm.persona_extra = "周末早起心情更好".into();
            llm.max_reply_chars = 320;
        }
        let edited = apply(&f, SAMPLE).unwrap();
        let back = from_toml(&edited).unwrap();
        assert!(back.reply_in_group_on_name);
        assert_eq!(back.group_cooldown_secs, 20);
        assert_eq!(back.human_takeover_secs, 120);
        assert_eq!(back.ignore_senders, vec!["wxid_robot"]);
        assert_eq!(back.fallbacks, vec!["再说一遍", "没听清"]);
        let back_llm = back.llm.unwrap();
        assert_eq!(back_llm.persona_extra, "周末早起心情更好");
        assert_eq!(back_llm.max_reply_chars, 320);
    }

    /// 会话级覆盖只存在于原文里（表单不编辑它），保存其它字段时必须原样保留。
    #[test]
    fn session_overrides_survive_editing() {
        let text = "targets = [\"wxid_a\"]\nallow = [\"*\"]\nfallback = \"全局\"\n\n\
[sessions.\"wxid_a\"]\ndraft_mode = true\nfallback = \"会话兜底\"\n\n\
[sessions.\"wxid_a\".keywords]\n\"在吗\" = \"在的\"\n";
        let mut f = from_toml(text).unwrap();
        f.group_cooldown_secs = 15;
        f.fallbacks = vec!["全局甲".into(), "全局乙".into()];
        let out = apply(&f, text).unwrap();
        assert!(out.contains("[sessions.\"wxid_a\"]"), "{out}");
        assert!(out.contains("draft_mode = true"), "{out}");
        assert!(out.contains("fallback = \"会话兜底\""), "{out}");
        assert!(out.contains("\"在吗\" = \"在的\""), "{out}");
        assert!(out.contains("group_cooldown_secs = 15"), "{out}");
        // 再存一次（表单回读后原样投影）不能丢会话表
        let f2 = from_toml(&out).unwrap();
        let out2 = apply(&f2, &out).unwrap();
        assert!(out2.contains("[sessions.\"wxid_a\"]"), "{out2}");
        assert!(out2.contains("\"在吗\" = \"在的\""), "{out2}");
    }

    /// 带全部现代化新字段、注释、多行字符串与数组表的完整样本。
    const FULL_MODERN: &str = r##"# 顶部注释：随便改配置也不许丢我
targets = ["wxid_a", "12345@chatroom"]
allow = ["wxid_a", "12345@chatroom"]
admins = ["wxid_admin"]
command_prefix = "/"
wake_prefixes = ["鱼鱼", "在吗"]
ignore_at_all = false
follow_up_mode = "queue"
persona = "可爱"
reply_in_group = true
reply_in_group_only_at = true
reply_in_group_on_name = false
group_cooldown_secs = 15
human_takeover_secs = 120
ignore_senders = ["wxid_noise"]

# 兜底注释
fallback = "没听明白，你再说一遍？"
fallbacks = ["等一下", "稍后回你"]

[active_reply]
# 基础插话概率注释
enable = true
probability = 0.15
interest_keywords = ["游戏", "番剧"]
interest_probability = 0.5
cooldown_secs = 45
hourly_limit = 10

[segmented_reply]
enable = true
split_words = ["||", "｜｜"]
only_llm = true
max_segments = 3
min_chars = 2
max_split_chars = 200
interval_mode = "random"
interval_ms_min = 400
interval_ms_max = 1200

[safety]
input_block_words = ["银行卡密码"]
output_block_words = ["违禁词"]
output_block_regex = ['密码是\s*\d+']

[regex]
"^天气" = "看窗外"
'^\d+\.\d+$' = "是数字 {{match}}"

[llm]
enabled = true
base_url = "http://example.com/v1"
api_key = "${WXLINK_LLM_KEY}"
model = "deepseek-chat"
max_tokens = 300
temperature = 0.85
presence_penalty = -0.2
timeout_secs = 30
context_tokens = 150000
context_recent = 8
system_prompt = """
你是可爱的鱼。
保持简短。
"""

[[llm.fallback_models]]
model = "deepseek-backup"
base_url = "http://backup.example.com/v1"
api_key = "sk-backup"
timeout_secs = 20

[[llm.fallback_models]]
# 第二条备选注释：接口、Key、超时全部继承主接口
model = "deepseek-reasoner"

[llm.quota]
enabled = true
calls_per_hour = 30
calls_per_day = 200
daily_cost = 5.0

[personas."可爱"]
# 可爱预设注释
system_prompt = """
你叫小可爱。
说话软软的。
"""
persona_extra = "多用叠词"

[personas."冷静"]
system_prompt = "冷静分析，直接给结论"

[keywords]
"在吗" = "在的～"

[contains]
"拜拜" = "拜拜～"
"##;

    #[test]
    fn new_fields_are_noop_on_empty_and_minimal_config() {
        for src in ["", "targets = [\"x\"]\nallow = [\"x\"]\n"] {
            let f = from_toml(src).unwrap();
            assert_eq!(f.command_prefix, "/");
            assert_eq!(f.follow_up_mode, "queue");
            assert!(!f.ignore_at_all);
            assert!(f.admins.is_empty());
            assert!(f.wake_prefixes.is_empty());
            assert!(f.persona.is_none());
            assert!(f.regex.is_empty());
            assert!(f.personas.is_empty());
            assert_eq!(f.active_reply, ActiveReplyForm::default());
            assert_eq!(f.segmented_reply, SegmentedReplyForm::default());
            assert_eq!(
                f.segmented_reply.split_words,
                vec!["||".to_string(), "｜｜".to_string()]
            );
            assert_eq!(f.safety, SafetyForm::default());
            assert_eq!(
                apply(&f, src).unwrap(),
                src,
                "空配置/最小配置未改动必须逐字节不变"
            );
        }
    }

    #[test]
    fn modern_full_toml_reads_exact_and_is_noop_when_untouched() {
        let f = from_toml(FULL_MODERN).expect("完整样本必须能解析");
        assert_eq!(f.admins, vec!["wxid_admin"]);
        assert_eq!(f.command_prefix, "/");
        assert_eq!(f.wake_prefixes, vec!["鱼鱼", "在吗"]);
        assert!(!f.ignore_at_all);
        assert_eq!(f.follow_up_mode, "queue");
        assert_eq!(f.persona.as_deref(), Some("可爱"));

        assert!(f.active_reply.enable);
        assert_eq!(f.active_reply.probability, 0.15);
        assert_eq!(f.active_reply.interest_keywords, vec!["游戏", "番剧"]);
        assert_eq!(f.active_reply.interest_probability, 0.5);
        assert_eq!(f.active_reply.cooldown_secs, 45);
        assert_eq!(f.active_reply.hourly_limit, 10);

        assert!(f.segmented_reply.enable);
        assert_eq!(f.segmented_reply.split_words, vec!["||", "｜｜"]);
        assert!(f.segmented_reply.only_llm);
        assert_eq!(f.segmented_reply.max_segments, 3);
        assert_eq!(f.segmented_reply.min_chars, 2);
        assert_eq!(f.segmented_reply.max_split_chars, 200);
        assert_eq!(f.segmented_reply.interval_mode, "random");
        assert_eq!(f.segmented_reply.interval_ms_min, 400);
        assert_eq!(f.segmented_reply.interval_ms_max, 1200);

        assert_eq!(f.safety.input_block_words, vec!["银行卡密码"]);
        assert_eq!(f.safety.output_block_words, vec!["违禁词"]);
        assert_eq!(
            f.safety.output_block_regex,
            vec![r"密码是\s*\d+".to_string()]
        );

        assert_eq!(
            f.regex,
            vec![
                Rule {
                    key: "^天气".into(),
                    reply: "看窗外".into(),
                },
                Rule {
                    key: r"^\d+\.\d+$".into(),
                    reply: "是数字 {{match}}".into(),
                },
            ]
        );

        assert_eq!(f.personas.len(), 2);
        assert_eq!(f.personas[0].name, "可爱");
        assert!(f.personas[0].system_prompt.contains("你叫小可爱"));
        assert_eq!(f.personas[0].persona_extra, "多用叠词");
        assert_eq!(f.personas[1].name, "冷静");
        assert_eq!(f.personas[1].system_prompt, "冷静分析，直接给结论");
        assert_eq!(f.personas[1].persona_extra, "");

        let llm = f.llm.as_ref().expect("必须含 [llm]");
        assert_eq!(llm.top_p, None);
        assert_eq!(llm.presence_penalty, Some(-0.2));
        assert_eq!(
            llm.fallback_models,
            vec![
                FallbackModelForm {
                    model: "deepseek-backup".into(),
                    base_url: "http://backup.example.com/v1".into(),
                    api_key: "sk-backup".into(),
                    timeout_secs: 20,
                    ..Default::default()
                },
                FallbackModelForm {
                    model: "deepseek-reasoner".into(),
                    base_url: String::new(),
                    api_key: String::new(),
                    timeout_secs: 0,
                    ..Default::default()
                },
            ]
        );

        assert_eq!(
            apply(&f, FULL_MODERN).unwrap(),
            FULL_MODERN,
            "含全部新字段的未改动配置重新投影必须逐字节不变"
        );
    }

    #[test]
    fn modern_edits_preserve_comments_multiline_and_array_of_tables() {
        let mut f = from_toml(FULL_MODERN).unwrap();
        f.active_reply.probability = 0.4;
        f.follow_up_mode = "steer".into();
        f.personas[0].persona_extra = "改成新的可爱补充".into();
        f.regex.push(Rule {
            key: r"^你好\s+(\w+)$".into(),
            reply: "你好呀 {{1}}".into(),
        });
        let llm = f.llm.as_mut().unwrap();
        llm.top_p = Some(0.9);

        let out = apply(&f, FULL_MODERN).unwrap();

        // a) 未改动的注释、表注释与多行字符串写法原样保留
        for needle in [
            "# 顶部注释：随便改配置也不许丢我",
            "# 兜底注释",
            "# 基础插话概率注释",
            "# 第二条备选注释：接口、Key、超时全部继承主接口",
            "# 可爱预设注释",
            "system_prompt = \"\"\"",
            "你是可爱的鱼。\n保持简短。\n",
            "你叫小可爱。\n说话软软的。\n",
            "[personas.\"冷静\"]\nsystem_prompt = \"冷静分析，直接给结论\"",
        ] {
            assert!(out.contains(needle), "未改动内容丢失：{needle}\n{out}");
        }

        // b) 改动值重新读回后等于新值
        let back = from_toml(&out).unwrap();
        assert_eq!(back.active_reply.probability, 0.4);
        assert_eq!(back.follow_up_mode, "steer");
        assert_eq!(back.personas[0].persona_extra, "改成新的可爱补充");
        assert_eq!(back.personas[1], f.personas[1]);
        assert_eq!(back.regex, f.regex);
        let back_llm = back.llm.as_ref().unwrap();
        assert_eq!(back_llm.top_p, Some(0.9));
        assert_eq!(
            back_llm.presence_penalty,
            Some(-0.2),
            "未改的浮点不能被 f32 尾巴改写"
        );
        assert_eq!(
            back_llm.fallback_models,
            f.llm.as_ref().unwrap().fallback_models
        );

        // c) fallback_models 必须仍是 [[llm.fallback_models]] 数组表结构，不是普通表或数组值
        let doc: DocumentMut = out.parse().expect("apply 输出必须是合法 TOML");
        assert_eq!(out.matches("[[llm.fallback_models]]").count(), 2, "{out}");
        let fb_item = &doc["llm"]["fallback_models"];
        assert!(fb_item.as_array().is_none(), "不能是普通数组值");
        assert!(fb_item.as_table().is_none(), "不能是普通 table");
        let aot = fb_item.as_array_of_tables().expect("必须是 ArrayOfTables");
        assert_eq!(aot.iter().count(), 2);
        let t0 = aot.get(0).unwrap();
        assert_eq!(
            t0.get("model").and_then(Item::as_str),
            Some("deepseek-backup")
        );
        assert_eq!(t0.get("timeout_secs").and_then(Item::as_integer), Some(20));
        let t1 = aot.get(1).unwrap();
        assert_eq!(
            t1.get("model").and_then(Item::as_str),
            Some("deepseek-reasoner")
        );
        assert!(!t1.contains_key("base_url"), "继承接口时不能写 base_url 键");
        assert!(!t1.contains_key("api_key"), "继承 Key 时不能写 api_key 键");
        assert!(
            !t1.contains_key("timeout_secs"),
            "继承超时时不能写 timeout_secs 键"
        );
        assert_eq!(
            doc["llm"]["quota"]["calls_per_day"].as_integer(),
            Some(200),
            "quota 不能被备选模型污染"
        );
        assert!(
            doc.get("presence_penalty").is_none(),
            "键必须在 [llm] 下而非顶层"
        );
        assert_eq!(
            doc["llm"]["presence_penalty"].as_float(),
            Some(-0.2),
            "未改动的 presence_penalty 保留原文值"
        );

        // 新增顶层标量键必须落在第一个 [段] 之前（后端 config_check 靠文本扫段落位置）
        let mut f2 = from_toml("targets = [\"x\"]\n\n[llm]\nenabled = true\n").unwrap();
        f2.admins = vec!["wxid_admin".into()];
        f2.command_prefix = "!".into();
        f2.wake_prefixes = vec!["喂".into()];
        f2.ignore_at_all = true;
        f2.follow_up_mode = "steer".into();
        f2.persona = Some("可爱".into());
        f2.personas.push(PersonaPresetForm {
            name: "可爱".into(),
            system_prompt: "甜".into(),
            persona_extra: String::new(),
        });
        let out2 = apply(&f2, "targets = [\"x\"]\n\n[llm]\nenabled = true\n").unwrap();
        let first_header = out2
            .lines()
            .position(|l| l.trim_start().starts_with('['))
            .unwrap_or(usize::MAX);
        for key in [
            "admins",
            "command_prefix",
            "wake_prefixes",
            "ignore_at_all",
            "follow_up_mode",
            "persona",
        ] {
            let pos = out2
                .lines()
                .position(|l| l.starts_with(&format!("{key} =")))
                .unwrap_or_else(|| panic!("缺少顶层键 {key}:\n{out2}"));
            assert!(pos < first_header, "{key} 不能写进任何 [段] 后面:\n{out2}");
        }
        assert!(
            !out2.contains("\n[personas]\n"),
            "不该多输出空壳 [personas] 段头: {out2}"
        );
        assert!(out2.contains("[personas.\"可爱\"]"), "{out2}");
        assert_eq!(from_toml(&out2).unwrap().personas, f2.personas);
    }

    #[test]
    fn removing_second_fallback_model_keeps_aot_and_removing_all_drops_it() {
        let mut f = from_toml(FULL_MODERN).unwrap();
        f.llm.as_mut().unwrap().fallback_models.remove(1);
        let out = apply(&f, FULL_MODERN).unwrap();
        assert_eq!(out.matches("[[llm.fallback_models]]").count(), 1, "{out}");
        let doc: DocumentMut = out.parse().unwrap();
        let aot = doc["llm"]["fallback_models"]
            .as_array_of_tables()
            .expect("删剩一条仍必须是数组表");
        assert_eq!(aot.iter().count(), 1);
        assert_eq!(
            from_toml(&out).unwrap().llm.unwrap().fallback_models,
            f.llm.as_ref().unwrap().fallback_models
        );
        assert!(out.contains("# 可爱预设注释"), "不相关段的注释不能丢");
        assert!(out.contains("system_prompt = \"\"\""), "多行字符串不能丢");
    }

    #[test]
    fn clearing_new_collections_removes_tables_and_arrays() {
        let mut f = from_toml(FULL_MODERN).unwrap();
        f.regex.clear();
        f.personas.clear();
        f.persona = None;
        f.llm.as_mut().unwrap().fallback_models.clear();
        let out = apply(&f, FULL_MODERN).unwrap();
        let doc: DocumentMut = out.parse().expect("清空后仍须是合法 TOML");
        assert!(doc.get("regex").is_none(), "[regex] 表必须整段移除: {out}");
        assert!(
            doc.get("personas").is_none(),
            "[personas] 表必须整段移除: {out}"
        );
        assert!(
            doc["llm"]
                .as_table()
                .unwrap()
                .get("fallback_models")
                .is_none(),
            "fallback_models 数组表必须移除，不留空壳: {out}"
        );
        assert!(!out.contains("[[llm.fallback_models]]"), "{out}");
        assert!(!out.contains("[personas"), "{out}");
        assert!(out.contains("[llm]"), "[llm] 主表不能被误删");
        assert!(out.contains("[llm.quota]"), "[llm.quota] 不能被误删");
        assert!(
            !out.contains("# 可爱预设注释"),
            "被删预设的注释随表一起移除"
        );
        let back = from_toml(&out).unwrap();
        assert!(back.regex.is_empty());
        assert!(back.personas.is_empty());
        assert!(back.persona.is_none());
        assert!(back.llm.unwrap().fallback_models.is_empty());

        // 同名非表键不是子表，不能因为表单 personas 为空就顺手删掉
        let non_table = "personas = \"user-note\"\ntargets = [\"x\"]\n";
        let f_nt = from_toml(non_table).unwrap();
        assert!(f_nt.personas.is_empty());
        assert_eq!(apply(&f_nt, non_table).unwrap(), non_table);
    }

    #[test]
    fn editing_new_fields_from_minimal_creates_sections_and_roundtrips() {
        let src = "targets = [\"x\"]\nallow = [\"x\"]\n";
        let mut f = from_toml(src).unwrap();
        f.command_prefix = "".into(); // 空串 = 关闭指令，必须能写出来
        f.follow_up_mode = "steer".into();
        f.ignore_at_all = true;
        f.admins = vec!["wxid_admin".into()];
        f.wake_prefixes = vec!["在吗".into()];
        f.active_reply.enable = true;
        f.active_reply.probability = 0.3;
        f.segmented_reply.max_segments = 4;
        f.safety.input_block_words = vec!["密码".into()];
        f.llm = Some(LlmForm {
            base_url: "http://main/v1".into(),
            api_key: "sk-main".into(),
            model: "main-model".into(),
            system_prompt: "你是助手".into(),
            top_p: Some(0.9),
            presence_penalty: Some(0.5),
            fallback_models: vec![FallbackModelForm {
                model: "fb-only-model".into(),
                base_url: String::new(),
                api_key: String::new(),
                timeout_secs: 0,
                ..Default::default()
            }],
            ..LlmForm::default()
        });

        let out = apply(&f, src).unwrap();
        assert!(out.contains("[active_reply]"), "{out}");
        assert!(out.contains("[segmented_reply]"), "{out}");
        assert!(out.contains("[safety]"), "{out}");
        assert!(out.contains("[[llm.fallback_models]]"), "{out}");
        assert!(
            out.contains("command_prefix = \"\""),
            "空串关闭指令要写出来: {out}"
        );

        let back = from_toml(&out).unwrap();
        assert_eq!(back.command_prefix, "");
        assert_eq!(back.follow_up_mode, "steer");
        assert!(back.ignore_at_all);
        assert_eq!(back.admins, vec!["wxid_admin"]);
        assert_eq!(back.wake_prefixes, vec!["在吗"]);
        assert_eq!(back.active_reply, f.active_reply);
        assert_eq!(back.segmented_reply, f.segmented_reply);
        assert_eq!(back.safety, f.safety);
        let back_llm = back.llm.unwrap();
        assert_eq!(back_llm.top_p, Some(0.9));
        assert_eq!(back_llm.presence_penalty, Some(0.5));
        assert_eq!(
            back_llm.fallback_models,
            f.llm.as_ref().unwrap().fallback_models
        );

        // 顶层再改回默认且不存在的键：回落时不再无意义重写
        let mut clean = from_toml(src).unwrap();
        clean.active_reply = ActiveReplyForm::default();
        clean.segmented_reply = SegmentedReplyForm::default();
        clean.safety = SafetyForm::default();
        assert_eq!(apply(&clean, src).unwrap(), src);
    }

    #[test]
    fn fallback_models_added_to_existing_quota_table_stay_under_llm() {
        let mut f = from_toml(SAMPLE).unwrap();
        let want = vec![
            FallbackModelForm {
                model: "备用甲".into(),
                base_url: "http://fb1/v1".into(),
                api_key: String::new(),
                timeout_secs: 15,
                ..Default::default()
            },
            FallbackModelForm {
                model: "备用乙".into(),
                base_url: String::new(),
                api_key: String::new(),
                timeout_secs: 0,
                ..Default::default()
            },
        ];
        f.llm.as_mut().unwrap().fallback_models = want.clone();
        let out = apply(&f, SAMPLE).unwrap();
        let doc: DocumentMut = out.parse().unwrap();
        assert!(doc["llm"]["quota"]
            .as_table()
            .unwrap()
            .get("fallback_models")
            .is_none());
        let aot = doc["llm"]["fallback_models"]
            .as_array_of_tables()
            .expect("必须是 llm 下的数组表");
        assert_eq!(aot.iter().count(), 2);
        assert_eq!(doc["llm"]["quota"]["calls_per_day"].as_integer(), Some(200));
        assert_eq!(from_toml(&out).unwrap().llm.unwrap().fallback_models, want);
        // 再存一次完全幂等
        assert_eq!(apply(&from_toml(&out).unwrap(), &out).unwrap(), out);
    }

    #[test]
    fn partial_new_subtables_and_f32_tails_do_not_dirty_text() {
        let src = "[segmented_reply]\nenable = true\n\n[active_reply]\nenable = true\nprobability = 0.15\n";
        let mut f = from_toml(src).unwrap();
        assert_eq!(
            f.segmented_reply.split_words,
            vec!["||".to_string(), "｜｜".to_string()],
            "缺 split_words 键时要读默认值"
        );
        assert_eq!(
            apply(&f, src).unwrap(),
            src,
            "部分配置的子表未改也不能补默认键"
        );

        // 模拟 f32 存进 f64 的尾巴：0.15f32 as f64 = 0.15000000596046448
        f.active_reply.probability = 0.15_f32 as f64;
        assert_eq!(
            apply(&f, src).unwrap(),
            src,
            "1e-4 容差内视为未改，不能把干净的 0.15 改成长尾浮点"
        );

        // 显式清空 split_words：必须写 [] 而不是删键（删键会恢复默认分隔词）
        f.segmented_reply.split_words.clear();
        let out = apply(&f, src).unwrap();
        assert!(out.contains("split_words = []"), "{out}");
        assert_eq!(
            from_toml(&out).unwrap().segmented_reply.split_words,
            Vec::<String>::new()
        );
    }

    #[test]
    fn top_p_and_presence_penalty_clear_removes_keys() {
        let mut f = from_toml(SAMPLE).unwrap();
        f.llm.as_mut().unwrap().top_p = Some(0.9);
        f.llm.as_mut().unwrap().presence_penalty = Some(0.1);
        let src = apply(&f, SAMPLE).unwrap();
        let f = from_toml(&src).unwrap();
        assert_eq!(f.llm.as_ref().unwrap().top_p, Some(0.9));
        assert_eq!(f.llm.as_ref().unwrap().presence_penalty, Some(0.1));
        assert_eq!(
            apply(&f, &src).unwrap(),
            src,
            "未改动的 top_p/presence_penalty 保留原格式"
        );

        let mut f2 = f;
        let llm = f2.llm.as_mut().unwrap();
        llm.top_p = None;
        llm.presence_penalty = None;
        let out = apply(&f2, &src).unwrap();
        let doc: DocumentMut = out.parse().unwrap();
        assert!(
            !doc["llm"].as_table().unwrap().contains_key("top_p"),
            "{out}"
        );
        assert!(
            !doc["llm"]
                .as_table()
                .unwrap()
                .contains_key("presence_penalty"),
            "{out}"
        );
        assert_eq!(from_toml(&out).unwrap().llm.unwrap().top_p, None);
    }
}

#[cfg(test)]
mod multimodal_form_tests {
    use super::*;

    #[test]
    fn multimodal_absent_noop_and_roundtrip() {
        let minimal = "targets = [\"x\"]\nallow = [\"x\"]\n";
        let f = from_toml(minimal).unwrap();
        assert_eq!(f.multimodal, MultimodalForm::default());
        assert_eq!(
            apply(&f, minimal).unwrap(),
            minimal,
            "无 [multimodal] 且表单默认时不得创建表"
        );

        let src = "# 注释保留\ntargets = [\"x\"]\nallow = [\"x\"]\n\n[multimodal]\n# 图片开关\nenable = true\nmax_image_edge = 1280\n";
        let f1 = from_toml(src).unwrap();
        assert!(f1.multimodal.enable);
        assert!(f1.multimodal.trigger_on_image);
        assert_eq!(f1.multimodal.jpeg_quality, 80);
        assert_eq!(
            apply(&f1, src).unwrap(),
            src,
            "只写了一个键时 apply 不得补齐其它默认键"
        );

        let mut f2 = f1.clone();
        f2.multimodal.enable = true;
        f2.multimodal.trigger_on_image = false;
        f2.multimodal.max_images_per_turn = 3;
        f2.multimodal.jpeg_quality = 85;
        f2.multimodal.include_recent_images = true;
        f2.multimodal.image_only_prompt = "重点看里面的文字".into();
        f2.multimodal.vision_fallback_text_only = false;
        let out = apply(&f2, src).unwrap();
        assert!(out.contains("# 注释保留") && out.contains("# 图片开关"));
        let back = from_toml(&out).unwrap();
        assert_eq!(back.multimodal, f2.multimodal);
        assert_eq!(
            apply(&back, &out).unwrap(),
            out,
            "第二次 apply 必须再次 noop"
        );
    }
}

#[cfg(test)]
mod billing_form_tests {
    use super::*;

    #[test]
    fn pricing_and_billing_mode_form_noop_and_roundtrip() {
        let minimal = "targets = [\"a\"]\nallow = [\"a\"]\n";
        let f0 = from_toml(minimal).unwrap();
        assert_eq!(
            apply(&f0, minimal).unwrap(),
            minimal,
            "默认表单不得凭空创建计费键"
        );

        let src = "# 注释保留\ntargets = [\"a\"]\nallow = [\"a\"]\n\n[llm]\nenabled = true\nbase_url = \"http://127.0.0.1/v1\"\napi_key = \"k\"\nsystem_prompt = \"\"\nprice_input = 2.5\nbilling_mode = \"subscription\"\n";
        let f1 = from_toml(src).unwrap();
        let l1 = f1.llm.as_ref().unwrap();
        assert_eq!(l1.billing_mode, "subscription");
        assert_eq!(l1.price_input, Some(2.5));
        let norm1 = apply(&f1, src).unwrap();
        assert!(
            norm1.contains("# 注释保留")
                && norm1.contains("price_input = 2.5")
                && norm1.contains("billing_mode = \"subscription\""),
            "注释与已填计费字段须保留: {norm1}"
        );
        assert_eq!(
            apply(&f1, &norm1).unwrap(),
            norm1,
            "首次规范化后二次 apply 必须逐字节 noop"
        );

        let mut f2 = f1.clone();
        {
            let l2 = f2.llm.as_mut().unwrap();
            l2.price_cache_hit = Some(0.3);
            l2.price_output = Some(6.0);
            l2.billing_mode = "metered".to_string();
        }
        let out = apply(&f2, src).unwrap();
        assert!(
            out.contains("# 注释保留"),
            "修改表单后顶层注释必须保留: {out}"
        );
        assert!(
            !out.contains("billing_mode"),
            "切回按量后应移除默认 billing_mode"
        );
        let back = from_toml(&out).unwrap();
        let bl = back.llm.as_ref().unwrap();
        assert_eq!(bl.price_cache_hit, Some(0.3));
        assert_eq!(bl.billing_mode, "metered");
        assert_eq!(
            apply(&back, &out).unwrap(),
            out,
            "第二次 apply 必须再次 noop"
        );
    }

    #[test]
    fn apply_strips_removed_subscription_plan_keys_from_legacy_toml() {
        let src = "# 注释保留\ntargets = [\"a\"]\nallow = [\"a\"]\n\n[llm]\nenabled = true\nbase_url = \"http://127.0.0.1/v1\"\napi_key = \"k\"\nmodel = \"glm-4.5\"\nbilling_mode = \"subscription\"\nsubscription_plan = \"glm-plan\"\n\n[[llm.fallback_models]]\nmodel = \"deepseek-chat\"\nsubscription_plan = \"glm-plan\"\n\n[[model_subscriptions]]\nname = \"glm-plan\"\nwindow_prompts = 300\n";
        let f = from_toml(src).unwrap();
        assert_eq!(f.llm.as_ref().unwrap().billing_mode, "subscription");
        assert_eq!(f.llm.as_ref().unwrap().fallback_models.len(), 1);

        let out = apply(&f, src).unwrap();
        assert!(
            !out.contains("model_subscriptions"),
            "旧套餐数组表应被清除: {out}"
        );
        assert!(
            !out.contains("subscription_plan"),
            "旧套餐绑定键应被清除: {out}"
        );
        assert!(out.contains("# 注释保留"), "无关注释须保留: {out}");
        assert!(
            out.contains("billing_mode = \"subscription\""),
            "包月计费模式本身保留: {out}"
        );
        assert_eq!(apply(&f, &out).unwrap(), out, "清理后二次 apply 必须 noop");
    }

    #[test]
    fn draft_mode_form_toggle_roundtrip_and_byte_exact_noop() {
        // 1) 原文缺键默认 false，且未改时绝不补写一行 draft_mode = false。
        let absent = "targets = [\"a\"]\nallow = [\"a\"]\n# 顶部注释\n";
        let mut f = from_toml(absent).unwrap();
        assert!(!f.draft_mode, "后端默认 draft_mode 为 false，表单必须一致");
        assert_eq!(
            apply(&f, absent).unwrap(),
            absent,
            "缺键未改必须逐字节 noop"
        );

        // 2) 缺键打开 → 写成 draft_mode = true，且注释保留；再打开态 apply 必须 noop。
        f.draft_mode = true;
        let on = apply(&f, absent).unwrap();
        let doc: DocumentMut = on.parse().unwrap();
        assert_eq!(doc["draft_mode"].as_bool(), Some(true));
        assert!(on.contains("# 顶部注释"), "注释不能丢: {on}");
        let f_on = from_toml(&on).unwrap();
        assert!(f_on.draft_mode);
        assert_eq!(apply(&f_on, &on).unwrap(), on, "开启后二次 apply 必须 noop");

        // 3) 原本就是 true 且带行尾注释的文件：关掉写回 false 原位更新、注释保留，且可逆。
        let src_on = "draft_mode = true  # 先审后发\ntargets = [\"a\"]\nallow = [\"a\"]\n";
        let mut f2 = from_toml(src_on).unwrap();
        assert!(f2.draft_mode);
        assert_eq!(
            apply(&f2, src_on).unwrap(),
            src_on,
            "已开启原样投影必须逐字节 noop"
        );
        f2.draft_mode = false;
        let off = apply(&f2, src_on).unwrap();
        let doc_off: DocumentMut = off.parse().unwrap();
        assert_eq!(doc_off["draft_mode"].as_bool(), Some(false));
        assert!(off.contains("先审后发"), "行尾注释不能丢: {off}");
        assert_eq!(apply(&f2, &off).unwrap(), off, "关闭后二次 apply 必须 noop");
    }

    #[test]
    fn agent_form_roundtrip_and_default_is_noop() {
        let absent = "# 顶部注释\ntargets = [\"a\"]\nallow = [\"a\"]\n";
        let mut f = from_toml(absent).unwrap();
        assert_eq!(f.agent, AgentForm::default());
        assert_eq!(
            apply(&f, absent).unwrap(),
            absent,
            "未改默认 agent 必须逐字节 noop"
        );

        f.agent.enabled = true;
        f.agent.allow_mood_adjust = false;
        f.agent.allow_moments = true;
        f.agent.max_steps = 6;
        f.agent.tool_result_max_chars = 3000;
        let saved = apply(&f, absent).unwrap();
        assert!(saved.contains("# 顶部注释"));
        let back = from_toml(&saved).unwrap();
        assert_eq!(back.agent, f.agent);
        assert_eq!(apply(&back, &saved).unwrap(), saved, "二次 apply 必须 noop");
    }
}
