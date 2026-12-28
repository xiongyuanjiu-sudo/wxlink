//! 助手配置：结构定义、加载、校验。
//!
//! # 为什么单独成模块（原本在 main.rs 里）
//!
//! engine 也要读写同一份配置。如果配置结构定义在 bin 里，
//! engine 就只能把结构抄一遍 —— 两份定义早晚会分叉，
//! 表现是「engine 认为合法、bot 认为非法」这种鬼问题。
//!
//! 移到 lib 里之后两边用同一份，校验规则也只有一份。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::llm_bridge::LlmSettings;

/// 单个会话的覆盖配置（`[sessions."<发送目标>"]`）。
///
/// # 为什么所有开关都是 Option
///
/// 缺省 = 继承顶层。用 `bool` 加 `default = false` 的话，
/// 没法区分「没写」和「显式覆盖成 false」——
/// 全局开了群聊回复，某个群想单独关掉就必须能写 `reply_in_group = false`。
/// 其余字段同理：只有写出来的字段才覆盖全局。
///
/// # 为什么关键词用合并而不是整表替换
///
/// 每个会话都重抄一遍全局关键词既啰嗦又容易漏同步；
/// 合并后只需写该会话额外要的/要改的，同键时会话值胜出。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionConfig {
    /// 覆盖 `draft_mode`。
    #[serde(default)]
    pub draft_mode: Option<bool>,

    /// 覆盖 `reply_in_group`。
    #[serde(default)]
    pub reply_in_group: Option<bool>,

    /// 覆盖 `reply_in_group_only_at`。
    #[serde(default)]
    pub reply_in_group_only_at: Option<bool>,

    /// 覆盖 `reply_in_group_on_name`。
    #[serde(default)]
    pub reply_in_group_on_name: Option<bool>,

    /// 覆盖 `group_cooldown_secs`。
    #[serde(default)]
    pub group_cooldown_secs: Option<u64>,

    /// 覆盖 `human_takeover_secs`。
    #[serde(default)]
    pub human_takeover_secs: Option<u64>,

    /// 覆盖 `ignore_senders`（整表替换，不是追加）。
    #[serde(default)]
    pub ignore_senders: Option<Vec<String>>,

    /// 叠加在全局 `keywords` 上的精确规则（同键覆盖全局）。
    #[serde(default)]
    pub keywords: BTreeMap<String, String>,

    /// 叠加在全局 `contains` 上的包含规则（同键覆盖全局）。
    #[serde(default)]
    pub contains: BTreeMap<String, String>,

    /// 覆盖全局 `fallback`。
    #[serde(default)]
    pub fallback: Option<String>,

    /// 覆盖全局 `fallbacks`（整表替换）。
    #[serde(default)]
    pub fallbacks: Option<Vec<String>>,

    /// 覆盖 `[llm].system_prompt`（空串 = 该会话用内置活人设）。
    ///
    /// 全局没有 `[llm]` 段时配置它不会生效，`validate()` 会直接拒绝启动。
    #[serde(default)]
    pub system_prompt: Option<String>,

    /// 追加在全局 `[llm].persona_extra` 之后的会话专属补充人设。
    #[serde(default)]
    pub persona_extra: Option<String>,

    /// 覆盖 `[active_reply].enable`：单独为某个群打开或关闭「看气氛主动插话」。
    #[serde(default)]
    pub active_reply: Option<bool>,

    /// 覆盖 `ignore_at_all`：该会话是否忽略 `@所有人`。
    #[serde(default)]
    pub ignore_at_all: Option<bool>,
}

/// 主动插话（看气氛说话）配置 `[active_reply]`，参考 AstrBot `active_reply` 与 MaiBot 概率发言。
///
/// 只对**群里未被 @ / 点名 / 引用**的普通聊天生效；被 @ 或命中规则时仍立即正常回复。
/// 配有独立冷却与每小时上限两道闸，防止概率发言变成话痨刷屏。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ActiveReplyConfig {
    /// 总开关。默认 `false`：不开启时群聊仍按 `reply_in_group_only_at` 的原有逻辑工作。
    pub enable: bool,
    /// 普通未唤醒群消息触发回复的基础概率（0.0~1.0）。按合并后的批次掷一次。
    pub probability: f64,
    /// 兴趣话题词：批次文本包含任一关键词时，概率改用 `interest_probability`。
    pub interest_keywords: Vec<String>,
    /// 命中兴趣词时的触发概率（0.0~1.0）。
    pub interest_probability: f64,
    /// 两次主动插话之间的最小间隔（秒）。独立于 `group_cooldown_secs`。
    pub cooldown_secs: u64,
    /// 滚动一小时内最多主动插话多少次（`0` = 不主动插话）。
    pub hourly_limit: u32,
}

impl Default for ActiveReplyConfig {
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

/// 分段回复（多气泡拟真发送）配置 `[segmented_reply]`，参考 AstrBot `segmented_reply`。
///
/// 开启后模型被允许用分隔词（默认 `||`）拆 1~3 个短气泡；发送由会话状态机逐气泡推进，
/// 气泡之间只走定时器等待，绝不阻塞 engine 主线程，且分段中途不会被其它回复插队。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SegmentedReplyConfig {
    /// 是否启用分段。默认 `false` 保持单气泡。
    pub enable: bool,
    /// 气泡分隔词列表（支持 `"||"`、`"｜｜"`、`"\n"` 等）。不能为空列表，也不允许空字符串。
    pub split_words: Vec<String>,
    /// 只对 LLM 结果分段（`true` 时规则/兜底/指令保持单条原样发出）。
    pub only_llm: bool,
    /// 单次回复最多拆成几个气泡（超出部分并入最后一段）。范围 1~5。
    pub max_segments: usize,
    /// 短于该字符数的碎片段并入相邻段，避免单独发一个「哈」。
    pub min_chars: usize,
    /// 整条回复超过该字数时不分段直接整发，避免长代码/长说明被切碎。
    pub max_split_chars: usize,
    /// 气泡间隔模式：`random`（在 min~max 间随机）或 `length`（按段字数占比取值）。
    pub interval_mode: String,
    /// 随机间隔下限（毫秒）。
    pub interval_ms_min: u64,
    /// 随机间隔上限（毫秒），必须 >= `interval_ms_min`。
    pub interval_ms_max: u64,
}

impl Default for SegmentedReplyConfig {
    fn default() -> Self {
        Self {
            enable: false,
            split_words: vec!["||".to_string(), "｜｜".to_string()],
            only_llm: true,
            max_segments: 3,
            min_chars: 2,
            max_split_chars: 200,
            interval_mode: "random".to_string(),
            interval_ms_min: 400,
            interval_ms_max: 1200,
        }
    }
}

/// 输入/输出内容安全过滤 `[safety]`，参考 AstrBot `content_safety` 与 LangBot 敏感词过滤。
///
/// 出站拦截命中时不发、也不进草稿队列，只产生一条 `skipped` 决策并在本地日志写明原因。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SafetyConfig {
    /// 入站消息包含任一屏蔽词（不区分大小写）时直接不回复，防止在敏感话题里被当枪使。
    pub input_block_words: Vec<String>,
    /// 候选回复包含任一拦截词（不区分大小写）时拦下不发。
    pub output_block_words: Vec<String>,
    /// 候选回复匹配任一正则时拦下不发（启动/热重载前预编译校验正则合法性）。
    pub output_block_regex: Vec<String>,
}

/// 一套可命名切换的人设预设（`[personas."名字"]`），支持聊天内 `/persona 名字` 切换。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PersonaPreset {
    /// 核心人设；留空表示基于内置「阿宁」原创人设。
    pub system_prompt: String,
    /// 叠加在该预设末尾的补充要求。
    pub persona_extra: String,
}

/// bot 配置。
///
/// # deny_unknown_fields 是必须的
///
/// 默认情况下 serde **静默忽略**未知字段。实测踩到的坑：
///
/// `toml
/// reply_in_grup = true   # 少写了一个 o
/// `
///
/// bot 会正常启动，横幅一切正常，但 reply_in_group 永远是 false，
/// **群聊设置无声失效**，且没有任何提示。
///
/// 加上这个属性后，拼写错误会在**启动时立刻报错并指出位置**，
/// 而不是让你在几小时后才发现某个配置从来没生效过。
/// 多模态图片理解配置 `[multimodal]`：让 bot 能看懂对方发来的微信图片（视觉模型输入）。
///
/// 只读定位并解密本地 `.dat` 图片到内存（不注入、不写临时图片文件），按像素上限缩放编码成 JPEG
/// 后以 OpenAI `image_url` 格式附在本轮 `user` 消息上发给模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MultimodalConfig {
    /// 多模态总开关。默认 `false`（视觉模型图片 token 较贵，且需要模型支持图片输入，由用户显式开启）。
    pub enable: bool,
    /// 对方发纯图片时是否允许触发回复（仍需过 `allow` 与群聊门禁；关闭时图片只作背景不单独触发）。
    pub trigger_on_image: bool,
    /// 一轮请求最多附带几张图片（1~4，默认 2），超出部分在文本里仍有「发过图」提示但不传像素。
    pub max_images_per_turn: usize,
    /// 图片最长边像素上限（256~4096，默认 1280），超出等比缩小以省 token 与带宽。
    pub max_image_edge: u32,
    /// JPEG 重编码质量（50~95，默认 80）。
    pub jpeg_quality: u8,
    /// 本轮新图不足 `max_images_per_turn` 时，是否顺带最近历史里的图片（默认 false 省钱，避免翻旧图）。
    pub include_recent_images: bool,
    /// 对方只发图片没配文字时的额外提示（追加在「（对方发来一张图片）」提示里；空 = 用默认提示）。
    pub image_only_prompt: String,
    /// 模型端点报「不支持图片/视觉输入」400 时，自动剥离图片降级纯文本重试一次（默认 true）。
    pub vision_fallback_text_only: bool,
}

impl Default for MultimodalConfig {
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

fn d_command_prefix() -> String {
    "/".to_string()
}

fn d_follow_up_mode() -> String {
    "queue".to_string()
}

fn d_inject_mode() -> String {
    "standard".to_string()
}

/// 现代化智能体工具循环配置 `[agent]`。
///
/// 默认 `enabled = false`（完全兼容既有纯对话行为）；开启后模型可通过 OpenAI 原生
/// `tools` / `tool_calls` 协议在单轮回复内执行多步受控查证与记忆沉淀。
/// 全部内置工具严格零注入且绑定当前会话作用域，不提供发送/改配置/执行命令等写权限工具。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    /// 是否开启智能体工具调用模式（默认 false）。
    pub enabled: bool,
    /// 单轮最大推理/工具回合数（1..=8，默认 4）。
    pub max_steps: usize,
    /// 单轮累计最多执行的工具调用次数（1..=16，默认 6）。
    pub max_tool_calls_per_turn: usize,
    /// 允许模型调用 `remember_fact` 写入当前会话长期记忆（默认 true）。
    pub allow_memory_write: bool,
    /// 允许模型在对话中调用 `adjust_mood` 自动微调本会话心情（默认 true；本轮调过即跳过冗余后台 MoodJudge）。
    pub allow_mood_adjust: bool,
    /// 允许模型调用 `search_chat_history` 检索**当前会话**历史消息（默认 true）。
    pub allow_history_search: bool,
    /// 允许模型在群聊中调用 `get_group_members` 查询**当前群**成员（默认 true）。
    pub allow_group_info: bool,
    /// 允许模型调用 `search_moments` 只读检索朋友圈摘要（跨会话隐私，默认 false）。
    pub allow_moments: bool,
    /// 允许模型调用 `search_favorites` 只读检索收藏夹摘要（跨会话隐私，默认 false）。
    pub allow_favorites: bool,
    /// 单次工具返回给模型的最大字符数（200..=8000，默认 2000）。
    pub tool_result_max_chars: usize,
}

impl Default for AgentConfig {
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

/// MCP 本地外部界面工具开关 `[mcp]`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpToolConfig {
    /// 是否暴露并允许 `wx_uia_send` / `wx_uia_draft`。默认 false：不在 tools/list 出现、调用也拒绝。
    pub enable_uia_write: bool,
}

/// 防撤回通道2（主动拦截 + Qt 原生角标）独立配置段 `[recall_guard]`。
///
/// 默认 `enabled=false`。自 2026-12-27 起本结构仅作 `bot-config.toml` 旧版 TOML 的兼容解析
/// （避免老配置文件因 `deny_unknown_fields` 被拒读）；通道2 的运行开关、全量/单会话过滤、
/// dry_run、角标与心跳自卸参数已迁移到 profile `[recall]` 段维护，engine 不再读本段驱动桥接。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecallGuardConfig {
    /// 是否启用通道2后台桥接（默认 false = 零 hook）。
    #[serde(default)]
    pub enabled: bool,
    /// 旧版会话过滤字段（仅兼容解析保留；全量拦截语义请使用 profile `[recall]` 的 `all_sessions`/`filter_session`）。
    #[serde(default)]
    pub filter_session: String,
    /// 只记录不拦截（默认 false；true 时微信原生撤回照常执行）。
    #[serde(default)]
    pub dry_run: bool,
    /// 被拦截后是否在保留的原消息气泡旁贴 Qt 原生角标（默认 true）。
    #[serde(default = "d_recall_badge_enabled")]
    pub badge_enabled: bool,
    /// 角标显示文案（默认 "已防撤回"）。
    #[serde(default = "d_recall_badge_text")]
    pub badge_text: String,
}

fn d_recall_badge_enabled() -> bool {
    true
}

fn d_recall_badge_text() -> String {
    "已防撤回".to_string()
}

impl Default for RecallGuardConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            filter_session: String::new(),
            dry_run: false,
            badge_enabled: d_recall_badge_enabled(),
            badge_text: d_recall_badge_text(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BotConfig {
    /// 要监控的会话（wxid / 群 id / Msg_ 表名）
    pub targets: Vec<String>,

    /// 发送白名单。**空 = 拒绝一切发送**。
    #[serde(default)]
    pub allow: Vec<String>,

    /// 草稿模式：生成的回复只进入待审批队列，不直接发送。
    ///
    /// # 为什么默认 false
    ///
    /// 这是「先审后发」的额外安全层，但会让回复停在队列里等人操作。
    /// 没明确打开时保持现有的直发 / dry-run 行为，避免升级后 bot 突然不回消息。
    #[serde(default)]
    pub draft_mode: bool,

    /// 是否回复群消息。默认 false —— 群里自动回复很容易打扰人。
    #[serde(default)]
    pub reply_in_group: bool,

    /// 群聊开启回复时，是否仅在被 @（`@我` 或 `@所有人`）时才回复。
    #[serde(default)]
    pub reply_in_group_only_at: bool,

    /// `reply_in_group_only_at = true` 时，是否同时响应消息点名（叫当前人设名）或直接引用我的消息。
    #[serde(default)]
    pub reply_in_group_on_name: bool,

    /// 群聊同群冷却时间（秒，0 = 不额外冷却）。开启后两次自动回复间隔小于此值会跳过，防止在活跃群刷屏。
    #[serde(default)]
    pub group_cooldown_secs: u64,

    /// 人工介入接管秒数（0 = 关闭）。当主人自己在某会话里手打发出一条非 bot 消息，自动暂停该会话自动回复指定秒数。
    #[serde(default)]
    pub human_takeover_secs: u64,

    /// 忽略的发送者列表（wxid 或群内展示名）。命中则直接跳过，常用于屏蔽其他机器人或刷屏账号。
    #[serde(default)]
    pub ignore_senders: Vec<String>,

    /// 群消息回复到哪个会话。为空时用消息来源会话。
    #[serde(default)]
    pub group_target: Option<String>,

    /// 精确匹配：文本 == key 时回 value。
    #[serde(default)]
    pub keywords: BTreeMap<String, String>,

    /// 包含匹配：文本包含 key 时回 value。
    #[serde(default)]
    pub contains: BTreeMap<String, String>,

    /// 兜底回复。None = 不回。
    #[serde(default)]
    pub fallback: Option<String>,

    /// 多条轮换兜底回复（非空时优先按顺序轮换使用，避免每次复读同一句兜底）。
    #[serde(default)]
    pub fallbacks: Vec<String>,

    /// LLM 配置。None = 纯规则模式。
    ///
    /// # 为什么是 Option 而不是带 enabled 的结构
    ///
    /// 不写 [llm] 段 = 完全不用 LLM，这是最安全的默认。
    /// 写了段但 enabled = false 也行（方便临时关闭而不删配置）。
    #[serde(default)]
    pub llm: Option<LlmSettings>,

    /// 按会话覆盖的配置。键是**发送目标**（私聊 wxid / 群 wxid / `group_target`），
    /// 没写覆盖的字段继承顶层。
    ///
    /// 用 BTreeMap 保证遍历与错误信息的顺序稳定，便于测试与 diff。
    #[serde(default)]
    pub sessions: BTreeMap<String, SessionConfig>,

    /// 常驻注入模式。默认 `false`（每次操作注入一次）。
    ///
    /// # 打开之后发生什么
    ///
    /// engine 启动时注入一次，之后一直复用同一份 DLL 和同一批 sqlite 句柄；
    /// engine 退出时把它卸载掉。
    ///
    /// 实测收益：20 次操作从「20 次注入 / 约 7 秒」降到「0 次注入 / 1.76 秒」。
    /// 更重要的是**降低对微信的侵入性** —— `discover` 每次要扫 4GB 内存、
    /// 对 400 多个候选句柄调用微信自己的 sqlite 函数。
    ///
    /// # 为什么默认 false
    ///
    /// 常驻引入四个新状态（泵线程 / 心跳 / 失效检测 / 卸载时机）。
    /// 新机制默认不启用，用户明确打开才生效 —— 和 `live` 同一个原则。
    /// 出问题改回 `false` 就完全回到旧行为，不用改代码重编译。
    ///
    /// 详细原理见 `docs/RESIDENT-INJECTION-FEASIBILITY.md`。
    #[serde(default)]
    pub resident: bool,

    /// 管理员 wxid 列表。空列表 = 不开放任何需要管理员权限的远程写指令（如切换模型、改记忆）。
    #[serde(default)]
    pub admins: Vec<String>,

    /// 会话内指令前缀（默认 `"/"`；空串 = 关闭斜杠指令功能）。长度最多 4 个字符。
    #[serde(default = "d_command_prefix")]
    pub command_prefix: String,

    /// 普通聊天唤醒前缀（如 `["ai", "问："]`）。空 = 不要求前缀；非空时普通文本
    /// 须以任一前缀开头才触发（精确/正则/包含规则与斜杠指令不受前缀限制）。送入模型前剥掉前缀。
    #[serde(default)]
    pub wake_prefixes: Vec<String>,

    /// 是否把 `@所有人` 当作「@ 我」。默认 `false`（与历史行为一致）；设 `true` 时 `@所有人` 不再触发 only-at 回复。
    #[serde(default)]
    pub ignore_at_all: bool,

    /// 模型生成期间收到新消息的处理方式：`queue`（默认，排队等当前回复结束）或 `steer`（取消当前生成，合并新消息后重算）。
    #[serde(default = "d_follow_up_mode")]
    pub follow_up_mode: String,

    /// 注入方式：`standard`（默认，CreateRemoteThread + LoadLibrary，模块在
    /// PEB 模块表里可见）或 `reflective`（手工映射，不经过加载器、进程里
    /// 没有模块记录）。环境变量 `WXLINK_INJECT_MODE` 优先于这里。
    #[serde(default = "d_inject_mode")]
    pub inject_mode: String,

    /// 默认人设预设名（指向 `[personas."名字"]`）；None/留空 = 用 `[llm].system_prompt` 原逻辑。
    #[serde(default)]
    pub persona: Option<String>,

    /// 主动插话参数。
    #[serde(default)]
    pub active_reply: ActiveReplyConfig,

    /// 分段回复参数。
    #[serde(default)]
    pub segmented_reply: SegmentedReplyConfig,

    /// 正则规则表 `[regex]`：键为正则表达式，值为回复模板（支持 `{{match}}`/`{{1}}`/`{{sender}}`/`{{time}}`）。
    /// 优先级：精确 keywords → 正则 regex → 包含 contains → LLM → 兜底。
    #[serde(default)]
    pub regex: BTreeMap<String, String>,

    /// 命名人设预设集合 `[personas."名字"]`，可通过配置 `persona` 或聊天内 `/persona` 指令切换。
    #[serde(default)]
    pub personas: BTreeMap<String, PersonaPreset>,

    /// 内容安全过滤参数 `[safety]`。
    #[serde(default)]
    pub safety: SafetyConfig,

    /// 多模态图片理解参数 `[multimodal]`。
    #[serde(default)]
    pub multimodal: MultimodalConfig,

    /// MCP 本地界面写入开关 `[mcp]`。
    #[serde(default)]
    pub mcp: McpToolConfig,

    /// 防撤回通道2 独立配置 `[recall_guard]`（独立于自动回复 bot 逻辑，默认关闭）。
    #[serde(default)]
    pub recall_guard: RecallGuardConfig,

    /// 现代化智能体工具循环配置 `[agent]`（默认关闭）。
    #[serde(default)]
    pub agent: AgentConfig,
}

impl Default for BotConfig {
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
            keywords: BTreeMap::new(),
            contains: BTreeMap::new(),
            fallback: None,
            fallbacks: Vec::new(),
            llm: None,
            sessions: BTreeMap::new(),
            resident: false,
            admins: Vec::new(),
            command_prefix: d_command_prefix(),
            wake_prefixes: Vec::new(),
            ignore_at_all: false,
            follow_up_mode: d_follow_up_mode(),
            inject_mode: d_inject_mode(),
            persona: None,
            active_reply: ActiveReplyConfig::default(),
            segmented_reply: SegmentedReplyConfig::default(),
            regex: BTreeMap::new(),
            personas: BTreeMap::new(),
            safety: SafetyConfig::default(),
            multimodal: MultimodalConfig::default(),
            mcp: McpToolConfig::default(),
            recall_guard: RecallGuardConfig::default(),
            agent: AgentConfig::default(),
        }
    }
}

impl BotConfig {
    /// 从文件加载：结构检查 -> TOML 解析 -> bot 语义校验（供 bot 启动/试算使用）。
    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("读配置失败 {}: {e}", path.display()))?;
        Self::parse(&text)
    }

    /// 宿主（engine / GUI）读取配置：只校验结构、字段类型和 TOML 语法，不要求 bot 已配置好。
    ///
    /// 为什么拆开：整个软件的配置文件不该因为没有填 targets / allow / 回复规则就打不开界面。
    /// 真正启动 bot（`bot_set` / 独立 bot 进程）仍调用严格的 `load` / `validate`。
    pub fn load_host(path: &std::path::Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("读配置失败 {}: {e}", path.display()))?;
        Self::parse_host(&text)
    }

    /// 从**文本**解析（不碰磁盘），执行完整 bot 语义校验。
    pub fn parse(text: &str) -> Result<Self, String> {
        let cfg = Self::parse_host(text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// 从文本解析宿主配置（不碰磁盘、不要求 bot 字段非空）。
    pub fn parse_host(text: &str) -> Result<Self, String> {
        // 解析前先做结构检查。
        //
        // 这一步必须在 toml::from_str 之前 —— 一旦解析完，
        // 写错位置的键就已经归属于某个段了，原始信息丢失。
        let structural = crate::config_check::structural_problems(text);
        if !structural.is_empty() {
            let mut msg = String::from("配置结构有问题：");
            for p in &structural {
                msg.push_str(&format!("\n  • {p}"));
            }
            return Err(msg);
        }

        toml::from_str(text).map_err(|e| format!("配置解析失败: {e}"))
    }

    /// 语义校验。
    ///
    /// # 为什么一次性收集所有问题
    ///
    /// 原来遇到第一个问题就 return，于是修一个、跑一次、又发现一个 ——
    /// 配置项多了以后这个循环很难受。现在全部收集完一起报。
    pub fn validate(&self) -> Result<(), String> {
        let mut problems: Vec<String> = Vec::new();

        if self.targets.is_empty() {
            problems.push("targets 不能为空（至少要盯一个会话）".into());
        }
        if self.allow.is_empty() {
            problems.push("allow 不能为空 —— 发送白名单是硬性要求（空 = 拒绝一切发送）".into());
        }

        // 规则全空：大概率是整段漏了，起来也不会回任何消息
        //
        // 会话级规则也算数：只给某个会话配规则是合法用法，不能误报成「一条规则都没有」。
        let session_has_rules = self.sessions.values().any(|s| {
            !s.keywords.is_empty()
                || !s.contains.is_empty()
                || s.fallback.is_some()
                || s.fallbacks.as_ref().is_some_and(|v| !v.is_empty())
        });
        // 启用中的 LLM 本身就是一种回复来源：允许用户不配规则也不配 fallback（模型故障时保持沉默），
        // 与 BOT.md「都没配 -> 不回（保持没命中就沉默）」的契约一致。只有 LLM 也没开时才要求至少有规则或兜底。
        let llm_enabled = self.llm.as_ref().is_some_and(|l| l.enabled);
        if self.keywords.is_empty()
            && self.contains.is_empty()
            && self.regex.is_empty()
            && self.fallback.is_none()
            && self.fallbacks.is_empty()
            && !session_has_rules
            && !llm_enabled
        {
            problems.push(
                "一条规则都没有（keywords / contains / fallback / fallbacks 及会话覆盖全空），bot 不会回复任何消息"
                    .into(),
            );
        }

        // 空关键词
        if self.keywords.keys().any(|k| k.trim().is_empty()) {
            problems.push("keywords 里有空关键词（空串永远无法被精确匹配）".into());
        }
        if self.contains.keys().any(|k| k.trim().is_empty()) {
            problems.push("contains 里有空关键词（空串会匹配所有消息，运行时已自动跳过）".into());
        }

        // 空回复
        let empty_reply = self
            .keywords
            .iter()
            .chain(self.contains.iter())
            .find(|(_, v)| v.trim().is_empty())
            .map(|(k, _)| k.clone());
        if let Some(k) = empty_reply {
            problems.push(format!("规则 {k:?} 的回复内容是空的"));
        }

        if !self.fallbacks.is_empty() && self.fallbacks.iter().all(|s| s.trim().is_empty()) {
            problems.push("fallbacks 配置了列表但全为空白字符串".into());
        }

        // 群聊配置矛盾
        let has_group_target = self
            .targets
            .iter()
            .any(|t| t.ends_with("@chatroom") || t.starts_with("Msg_"));
        if self.reply_in_group && self.group_target.is_none() && !has_group_target {
            problems.push(
                "reply_in_group = true 但 targets 里没有群会话，也没配 group_target —— \
                 群消息实际不会被回复"
                    .into(),
            );
        }

        // ★ LLM 启用但 key 解析不出来 —— 必须在启动时拦下。
        //
        // # 为什么这条特别重要
        //
        // 真实事故：用户配了 `api_key = "${WXLINK_LLM_KEY}"`，
        // 但环境变量从没设过。结果：
        //
        // 1. `Responder::new` 里 `build_client` 失败，**静默**把 LLM 关掉
        // 2. bot 照常启动，界面显示「LLM 已配置、已启用」
        // 3. 每条消息都走兜底回复
        //
        // 用户在界面上看到的是一堆"唔…这个我不太确定诶"，
        // 而配置编辑器里 `enabled = true` 明明白白 ——
        // **配置说开着，实际没开**，这是最误导人的状态。
        //
        // 那行 `⚠ LLM 未启用` 打印在 bot 启动时的 stdout 上，
        // 而 engine 是后台进程，没人会去看那个窗口。
        //
        // 所以：解析不出 key 就**拒绝启动**，让错误出现在用户能看见的地方。
        //
        // 注意：只检查 key，不检查网络。端点连不上是运行时问题，
        // 不该阻止 bot 启动（网络抖动不该让服务起不来）。
        if let Some(llm) = &self.llm {
            if llm.enabled {
                let raw = llm.api_key.trim();
                if raw.is_empty() {
                    problems.push(
                        "LLM 已启用但 llm.api_key 为空 —— 填 key 或写成 ${环境变量名}".into(),
                    );
                } else if let Some(var) = raw.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
                    if std::env::var(var).is_err() {
                        problems.push(format!(
                            "LLM 已启用，但环境变量 {var} 未设置 —— \
                             bot 会静默降级成兜底回复。请先设置它（setx {var} \"...\"）"
                        ));
                    }
                }
            }
        }

        // 智能体参数边界校验
        if !(1..=8).contains(&self.agent.max_steps) {
            problems.push(format!(
                "agent.max_steps={} 超出范围（应为 1..=8）",
                self.agent.max_steps
            ));
        }
        if !(1..=16).contains(&self.agent.max_tool_calls_per_turn) {
            problems.push(format!(
                "agent.max_tool_calls_per_turn={} 超出范围（应为 1..=16）",
                self.agent.max_tool_calls_per_turn
            ));
        }
        if !(200..=8000).contains(&self.agent.tool_result_max_chars) {
            problems.push(format!(
                "agent.tool_result_max_chars={} 超出范围（应为 200..=8000）",
                self.agent.tool_result_max_chars
            ));
        }

        // 会话级覆盖逐项校验。
        //
        // 关键词/回复为空、fallbacks 全空这类错误在解析阶段看不出来，
        // 不在这里拦住就会变成「这个会话永远不命中 / 永远说不出话」。
        for (target, s) in &self.sessions {
            if target.trim().is_empty() {
                problems.push("sessions 里有空的会话键（键必须是发送目标 wxid / 群 id）".into());
                continue;
            }
            let scope = format!("sessions.{target:?}");

            if s.keywords.keys().any(|k| k.trim().is_empty()) {
                problems.push(format!(
                    "{scope}.keywords 里有空关键词（空串永远无法被精确匹配）"
                ));
            }
            if s.contains.keys().any(|k| k.trim().is_empty()) {
                problems.push(format!(
                    "{scope}.contains 里有空关键词（空串会匹配所有消息，运行时已自动跳过）"
                ));
            }
            if let Some((k, _)) = s
                .keywords
                .iter()
                .chain(s.contains.iter())
                .find(|(_, v)| v.trim().is_empty())
            {
                problems.push(format!("{scope} 规则 {k:?} 的回复内容是空的"));
            }
            if s.fallback.as_deref().is_some_and(|f| f.trim().is_empty()) {
                problems.push(format!(
                    "{scope}.fallback 不能是空字符串（想取消兜底请不要在会话里写 fallback）"
                ));
            }
            if let Some(fbs) = &s.fallbacks {
                if fbs.is_empty() || fbs.iter().all(|f| f.trim().is_empty()) {
                    problems.push(format!(
                        "{scope}.fallbacks 配置了列表但为空或全为空白字符串"
                    ));
                }
            }

            // 会话人设覆盖挂在全局 [llm] 上；没有 [llm] 段时写它不会生效。
            let has_persona_override = s
                .system_prompt
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty())
                || s.persona_extra
                    .as_deref()
                    .is_some_and(|p| !p.trim().is_empty());
            if has_persona_override && self.llm.is_none() {
                problems.push(format!(
                    "{scope} 配了 system_prompt / persona_extra，但顶层没有 [llm] 段 —— 人设覆盖不会生效"
                ));
            }
        }

        if self.command_prefix.chars().count() > 4
            || self.command_prefix.chars().any(char::is_whitespace)
        {
            problems.push(
                "command_prefix 不能含空白字符且长度不能超过 4 个字符（空串表示关闭指令）".into(),
            );
        }
        if self.wake_prefixes.iter().any(|w| w.trim().is_empty()) {
            problems.push("wake_prefixes 里不能有空字符串或纯空白前缀".into());
        }
        if self.follow_up_mode != "queue" && self.follow_up_mode != "steer" {
            problems.push(format!(
                "follow_up_mode 只能是 \"queue\"（排队）或 \"steer\"（插话合并），当前是 {:?}",
                self.follow_up_mode
            ));
        }
        let inject_mode_norm = self.inject_mode.trim().to_ascii_lowercase();
        if !matches!(
            inject_mode_norm.as_str(),
            "standard" | "loadlibrary" | "load_library" | "reflective"
        ) {
            problems.push(format!(
                "inject_mode 只能是 \"standard\"（默认 LoadLibrary，兼容 loadlibrary/load_library）或 \"reflective\"（反射加载，大小写不敏感），当前是 {:?}",
                self.inject_mode
            ));
        }

        let ar = &self.active_reply;
        if !ar.probability.is_finite() || !(0.0..=1.0).contains(&ar.probability) {
            problems.push("active_reply.probability 必须在 0.0~1.0 之间".into());
        }
        if !ar.interest_probability.is_finite() || !(0.0..=1.0).contains(&ar.interest_probability) {
            problems.push("active_reply.interest_probability 必须在 0.0~1.0 之间".into());
        }
        if ar.interest_keywords.iter().any(|k| k.trim().is_empty()) {
            problems.push("active_reply.interest_keywords 里不能有空字符串".into());
        }

        let sr = &self.segmented_reply;
        if sr.split_words.is_empty() || sr.split_words.iter().any(|w| w.is_empty()) {
            problems.push(
                "segmented_reply.split_words 至少要有一个分隔词，且不能含空字符串（空分隔词会切碎每个字）"
                    .into(),
            );
        }
        if !(1..=5).contains(&sr.max_segments) {
            problems.push("segmented_reply.max_segments 必须在 1~5 之间（防止多气泡刷屏）".into());
        }
        if !(50..=2000).contains(&sr.max_split_chars) {
            problems.push("segmented_reply.max_split_chars 必须在 50~2000 字之间".into());
        }
        if sr.interval_mode != "random" && sr.interval_mode != "length" {
            problems.push("segmented_reply.interval_mode 只能是 \"random\" 或 \"length\"".into());
        }
        if sr.interval_ms_min > sr.interval_ms_max || sr.interval_ms_max > 30_000 {
            problems.push(
                "segmented_reply 间隔需满足 interval_ms_min <= interval_ms_max 且 interval_ms_max <= 30000 毫秒"
                    .into(),
            );
        }

        if self.regex.keys().any(|k| k.trim().is_empty()) {
            problems.push("regex 里有空正则（空正则会匹配所有消息）".into());
        }
        for (k, v) in &self.regex {
            if !k.trim().is_empty() {
                if let Err(e) = regex::Regex::new(k) {
                    problems.push(format!("regex 规则 {k:?} 不是合法正则：{e}"));
                }
            }
            if v.trim().is_empty() {
                problems.push(format!("regex 规则 {k:?} 的回复模板是空的"));
            }
        }

        if !self
            .safety
            .input_block_words
            .iter()
            .all(|w| !w.trim().is_empty())
        {
            problems.push("safety.input_block_words 不能含空字符串（空词会屏蔽全部消息）".into());
        }
        if !self
            .safety
            .output_block_words
            .iter()
            .all(|w| !w.trim().is_empty())
        {
            problems.push("safety.output_block_words 不能含空字符串（空词会拦截全部回复）".into());
        }
        for (i, pat) in self.safety.output_block_regex.iter().enumerate() {
            if let Err(e) = regex::Regex::new(pat) {
                problems.push(format!(
                    "safety.output_block_regex 第 {} 条正则无效（{pat:?}）：{e}",
                    i + 1
                ));
            }
        }

        for (name, p) in &self.personas {
            if name.trim().is_empty() || name.trim() != name || name.contains(['\n', '\r']) {
                problems.push(format!(
                    "personas 的预设名 {name:?} 不能为空、不能首尾带空格或含换行"
                ));
            }
            if p.system_prompt.trim().is_empty() && p.persona_extra.trim().is_empty() {
                problems.push(format!(
                    "personas.{name:?} 的 system_prompt 和 persona_extra 不能同时为空（空预设切换过去等于没设）"
                ));
            }
        }
        if let Some(def_p) = self
            .persona
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !self.personas.contains_key(def_p) {
                problems.push(format!(
                    "顶层 persona = {def_p:?} 指定的预设不存在于 [personas] 里（请先在 [personas.\"{def_p}\"] 定义它）"
                ));
            }
        }

        if let Some(llm) = &self.llm {
            for p in llm.validate_sampling_and_fallbacks() {
                problems.push(p);
            }
            for p in llm.quota.validate() {
                problems.push(p);
            }
        }

        if !(1..=4).contains(&self.multimodal.max_images_per_turn) {
            problems.push(
                "multimodal.max_images_per_turn 必须在 1~4 之间（防止一次带太多图烧 token）".into(),
            );
        }
        if !(256..=4096).contains(&self.multimodal.max_image_edge) {
            problems.push("multimodal.max_image_edge 必须在 256~4096 像素之间".into());
        }
        if !(50..=95).contains(&self.multimodal.jpeg_quality) {
            problems.push("multimodal.jpeg_quality 必须在 50~95 之间".into());
        }
        if self.multimodal.image_only_prompt.chars().count() > 200 {
            problems.push("multimodal.image_only_prompt 不能超过 200 字".into());
        }

        if problems.is_empty() {
            return Ok(());
        }

        let mut msg = String::from("配置有问题：");
        for (i, p) in problems.iter().enumerate() {
            msg.push_str(&format!("\n  {}. {p}", i + 1));
        }
        Err(msg)
    }

    /// 取某会话的覆盖块（没配置返回 None）。
    pub fn session(&self, target: &str) -> Option<&SessionConfig> {
        self.sessions.get(target)
    }

    /// 该会话是否开启草稿模式（覆盖优先，否则继承顶层）。
    pub fn draft_mode_for(&self, target: &str) -> bool {
        self.session(target)
            .and_then(|s| s.draft_mode)
            .unwrap_or(self.draft_mode)
    }

    /// 该会话是否回复群消息。
    pub fn reply_in_group_for(&self, target: &str) -> bool {
        self.session(target)
            .and_then(|s| s.reply_in_group)
            .unwrap_or(self.reply_in_group)
    }

    /// 该会话群聊是否仅在被 @ 时回复。
    pub fn reply_in_group_only_at_for(&self, target: &str) -> bool {
        self.session(target)
            .and_then(|s| s.reply_in_group_only_at)
            .unwrap_or(self.reply_in_group_only_at)
    }

    /// 该会话群聊是否响应点名/引用。
    pub fn reply_in_group_on_name_for(&self, target: &str) -> bool {
        self.session(target)
            .and_then(|s| s.reply_in_group_on_name)
            .unwrap_or(self.reply_in_group_on_name)
    }

    /// 该会话的群聊冷却秒数。
    pub fn group_cooldown_secs_for(&self, target: &str) -> u64 {
        self.session(target)
            .and_then(|s| s.group_cooldown_secs)
            .unwrap_or(self.group_cooldown_secs)
    }

    /// 该会话人工介入后暂停自动回复的秒数。
    pub fn human_takeover_secs_for(&self, target: &str) -> u64 {
        self.session(target)
            .and_then(|s| s.human_takeover_secs)
            .unwrap_or(self.human_takeover_secs)
    }

    /// 该会话的忽略发送者列表（会话写了就整表替换全局）。
    pub fn ignore_senders_for(&self, target: &str) -> &[String] {
        self.session(target)
            .and_then(|s| s.ignore_senders.as_deref())
            .unwrap_or(&self.ignore_senders)
    }

    /// 该源会话是否启用主动插话（会话级 `active_reply` 覆盖 `[active_reply].enable`）。
    pub fn active_reply_for(&self, source: &str) -> bool {
        self.session(source)
            .and_then(|s| s.active_reply)
            .unwrap_or(self.active_reply.enable)
    }

    /// 该源会话是否忽略 `@所有人`。
    pub fn ignore_at_all_for(&self, source: &str) -> bool {
        self.session(source)
            .and_then(|s| s.ignore_at_all)
            .unwrap_or(self.ignore_at_all)
    }

    /// 判断发言人 wxid 是否在 `admins` 里（忽略首尾空白；空 `admins` 一律 false）。
    pub fn is_admin(&self, sender_wxid: Option<&str>) -> bool {
        let Some(w) = sender_wxid.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        self.admins.iter().any(|a| a.trim() == w)
    }

    /// 剥掉消息开头的唤醒前缀（若配了 `wake_prefixes` 且命中其一），返回剩余正文。
    pub fn strip_wake_prefix<'a>(&self, text: &'a str) -> &'a str {
        let t = text.trim();
        for w in &self.wake_prefixes {
            let w = w.trim();
            if !w.is_empty() {
                if let Some(rest) = t.strip_prefix(w) {
                    return rest.trim_start();
                }
            }
        }
        t
    }

    /// 默认配置路径。
    ///
    /// # 查找顺序（每一步都验文件真的存在）
    ///
    /// 1. **exe 同目录** —— 发布形态，`wxlink install` 的布局
    /// 2. **从 exe 往上找** —— 开发形态：exe 在 `target/release/`，
    ///    配置在项目根，需要往上两层
    /// 3. 当前工作目录
    /// 4. 兜底返回当前目录的相对路径（让错误信息里能看到路径）
    ///
    /// # 为什么第 2 步是必须的
    ///
    /// 踩过：在 `target/release/` 里直接跑 `wxlink-engine.exe`，
    /// 它只在 exe 同目录找配置，找不到就报「读配置失败 bot-config.toml:
    /// 系统找不到指定的文件」。
    ///
    /// 用户看到这个会以为配置坏了，实际上是**路径解析**的问题 ——
    /// 而且从错误信息里看不出它到底在哪个目录找的。
    ///
    /// 开发时 `cargo run` / 直接跑 target 里的 exe 是常态，
    /// 所以往上找是必须的，不是可选优化。
    pub fn default_path() -> std::path::PathBuf {
        wxlink_paths::default_config()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(targets: &[&str], allow: &[&str], keywords: &[(&str, &str)]) -> BotConfig {
        BotConfig {
            targets: targets.iter().map(|s| s.to_string()).collect(),
            allow: allow.iter().map(|s| s.to_string()).collect(),
            keywords: keywords
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn config_rejects_empty_targets() {
        let c = mk(&[], &["*"], &[]);
        assert!(c.validate().is_err());
    }

    #[test]
    fn default_host_template_reads_safely_but_cannot_start_bot() {
        let text = wxlink_paths::DEFAULT_BOT_CONFIG_TOML;
        let host = BotConfig::parse_host(text).expect("初始配置必须是合法宿主配置");
        assert!(host.targets.is_empty());
        assert!(host.allow.is_empty());
        assert!(!host.resident);
        assert!(host.draft_mode);
        assert!(
            BotConfig::parse(text).is_err(),
            "空目标/空白名单绝不能通过 bot 启动校验"
        );
    }

    #[test]
    fn recall_guard_section_parses_and_defaults_closed() {
        let d = BotConfig::parse_host("targets = []\n").unwrap();
        assert!(!d.recall_guard.enabled);
        assert!(d.recall_guard.filter_session.is_empty());
        assert!(!d.recall_guard.dry_run);
        assert!(d.recall_guard.badge_enabled);
        assert_eq!(d.recall_guard.badge_text, "已防撤回");

        let text = "targets = [\"wxid_a\"]\n[recall_guard]\nenabled = true\nfilter_session = \"wxid_demo_peer_a\"\ndry_run = true\nbadge_enabled = false\nbadge_text = \"拦截了\"\n";
        let c = BotConfig::parse_host(text).unwrap();
        assert!(c.recall_guard.enabled);
        assert_eq!(c.recall_guard.filter_session, "wxid_demo_peer_a");
        assert!(c.recall_guard.dry_run);
        assert!(!c.recall_guard.badge_enabled);
        assert_eq!(c.recall_guard.badge_text, "拦截了");
    }

    #[test]
    fn recall_guard_unknown_field_rejected_by_deny_unknown_fields() {
        let text = "[recall_guard]\nenabled = true\nenable_typo = true\n";
        assert!(
            BotConfig::parse_host(text).is_err(),
            "[recall_guard] 内拼错字段名必须被 deny_unknown_fields 拒绝"
        );
    }

    #[test]
    fn config_rejects_empty_allow() {
        let c = mk(&["filehelper"], &[], &[]);
        assert!(c.validate().is_err(), "白名单为空必须拒绝");
    }

    /// `resident` 必须默认 false，且能被配置显式打开。
    ///
    /// # 为什么这条要单独测
    ///
    /// `resident` 改变的是「我们的代码在微信进程里住多久」。
    /// 如果默认值写错成 true，所有用户都会在不知情的情况下
    /// 让我们的 DLL 常驻微信 —— 这是不该由默认值替用户决定的事。
    ///
    /// 反向也测：写了 `resident = true` 必须真的读成 true，
    /// 否则用户以为开了、实际每轮还在注入。
    #[test]
    fn resident_defaults_to_false_and_can_be_enabled() {
        let base = "targets = [\"a\"]\nallow = [\"a\"]\nfallback = \"x\"\n";

        let off = BotConfig::parse(base).expect("不写 resident 应当合法");
        assert!(!off.resident, "resident 必须默认 false —— 新机制默认不启用");

        let on = BotConfig::parse(&format!("{base}resident = true\n"))
            .expect("resident = true 应当合法");
        assert!(on.resident, "写了 resident = true 必须读成 true");
    }

    #[test]
    fn inject_mode_defaults_to_standard_and_rejects_unknown_values() {
        let base = "targets = [\"a\"]\nallow = [\"a\"]\nfallback = \"x\"\n";
        let d = BotConfig::parse(base).expect("不写 inject_mode 应当合法");
        assert_eq!(
            d.inject_mode, "standard",
            "默认必须是 standard（LoadLibrary）"
        );

        let r = BotConfig::parse(&format!("{base}inject_mode = \"reflective\"\n"))
            .expect("inject_mode = reflective 应当合法");
        assert_eq!(r.inject_mode, "reflective");

        for alias in ["REFLECTIVE", "Standard", "loadlibrary", "load_library"] {
            BotConfig::parse(&format!("{base}inject_mode = \"{alias}\"\n"))
                .unwrap_or_else(|e| panic!("inject_mode = {alias} 应当与 core 解析口径一致: {e}"));
        }

        let err = BotConfig::parse(&format!("{base}inject_mode = \"reflect\"\n"))
            .expect_err("拼错的注入方式必须拒绝，不能静默退回默认");
        assert!(err.contains("inject_mode"), "错误信息要指出字段: {err}");
    }

    /// LLM 启用但引用的环境变量没设置 —— 必须拒绝启动。
    ///
    /// # 回归背景
    ///
    /// 真实事故：`api_key = "${WXLINK_LLM_KEY}"`，但那个环境变量从没设过。
    /// `build_client` 失败后 LLM 被静默关掉，bot 照常启动，
    /// **每条消息都走兜底回复**。界面上配置编辑器还写着「LLM 已启用」。
    ///
    /// 用户看到一堆敷衍回复，只会以为模型不行，
    /// 根本不会想到是环境变量没设。所以这一步必须在启动时拦下。
    #[test]
    fn llm_enabled_but_env_var_missing_is_rejected() {
        let mut c = mk(&["filehelper"], &["filehelper"], &[("在吗", "在的")]);
        c.llm = Some(crate::llm_bridge::LlmSettings {
            enabled: true,
            base_url: "http://127.0.0.1:3000/v1".into(),
            // 这个名字基本不可能存在
            api_key: "${WXLINK_DEFINITELY_NOT_SET_VAR_98765}".into(),
            model: "m".into(),
            system_prompt: "你是助手".into(),
            max_tokens: 100,
            temperature: 0.8,
            timeout_secs: 30,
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
        });
        let e = c.validate().expect_err("环境变量缺失必须拒绝启动");
        assert!(
            e.contains("WXLINK_DEFINITELY_NOT_SET_VAR_98765"),
            "错误信息要指出是哪个环境变量: {e}"
        );
        assert!(
            e.contains("兜底") || e.contains("静默"),
            "要说明后果，否则用户不知道这有多严重: {e}"
        );
    }

    /// 环境变量真的存在时不能误报。
    #[test]
    fn llm_enabled_with_existing_env_var_passes() {
        std::env::set_var("WXLINK_TEST_LLM_KEY_OK", "sk-test-value");
        let mut c = mk(&["filehelper"], &["filehelper"], &[("在吗", "在的")]);
        c.llm = Some(crate::llm_bridge::LlmSettings {
            enabled: true,
            base_url: "http://127.0.0.1:3000/v1".into(),
            api_key: "${WXLINK_TEST_LLM_KEY_OK}".into(),
            model: "m".into(),
            system_prompt: "你是助手".into(),
            max_tokens: 100,
            temperature: 0.8,
            timeout_secs: 30,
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
        });
        assert!(c.validate().is_ok(), "{:?}", c.validate());
        std::env::remove_var("WXLINK_TEST_LLM_KEY_OK");
    }

    /// LLM 没启用时，key 缺失不该阻止启动（纯规则模式是合法的）。
    #[test]
    fn disabled_llm_does_not_require_key() {
        let mut c = mk(&["filehelper"], &["filehelper"], &[("在吗", "在的")]);
        c.llm = Some(crate::llm_bridge::LlmSettings {
            enabled: false,
            base_url: "http://127.0.0.1:3000/v1".into(),
            api_key: "${WXLINK_DEFINITELY_NOT_SET_VAR_98765}".into(),
            model: "m".into(),
            system_prompt: "你是助手".into(),
            max_tokens: 100,
            temperature: 0.8,
            timeout_secs: 30,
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
        });
        assert!(
            c.validate().is_ok(),
            "纯规则模式是合法配置，不该因为没用 LLM 就拒绝启动"
        );
    }

    /// `draft_mode` 默认 false（升级不改变现有直发/dry-run 行为），显式打开要生效。
    #[test]
    fn draft_mode_defaults_to_false_and_can_be_enabled() {
        let base = "targets = [\"a\"]\nallow = [\"a\"]\nfallback = \"x\"\n";
        let off = BotConfig::parse(base).expect("不写 draft_mode 应当合法");
        assert!(!off.draft_mode, "draft_mode 默认必须 false");

        let on = BotConfig::parse(&format!("{base}draft_mode = true\n"))
            .expect("draft_mode = true 应当合法");
        assert!(on.draft_mode, "写了 draft_mode = true 必须读成 true");
    }

    #[test]
    fn config_accepts_valid() {
        let c = mk(&["filehelper"], &["filehelper"], &[("在吗", "在的")]);
        assert!(c.validate().is_ok(), "{:?}", c.validate());
    }

    #[test]
    fn config_rejects_no_rules_at_all() {
        let c = mk(&["filehelper"], &["filehelper"], &[]);
        let e = c.validate().expect_err("应该拒绝");
        assert!(e.contains("一条规则都没有"), "错误信息要说清楚: {e}");
    }

    #[test]
    fn llm_enabled_allows_empty_rules_and_fallback_for_silence() {
        let mut c = mk(&["filehelper"], &["filehelper"], &[]);
        c.llm = Some(
            toml::from_str(
                r#"
enabled = true
base_url = "https://example.invalid/v1"
api_key = "synthetic-test-key"
system_prompt = ""
"#,
            )
            .expect("合成 LLM 设置可解析"),
        );
        assert!(
            c.validate().is_ok(),
            "启用 LLM 时允许不配规则和兜底（失败沉默），实际: {:?}",
            c.validate()
        );

        // LLM 显式关闭时仍恢复「不能一个回复来源都没有」的拦截。
        if let Some(llm) = c.llm.as_mut() {
            llm.enabled = false;
        }
        assert!(c.validate().is_err());
    }

    #[test]
    fn config_rejects_empty_keyword() {
        let c = mk(&["x"], &["x"], &[("", "回复")]);
        let e = c.validate().expect_err("空关键词应被拒绝");
        assert!(e.contains("空关键词"), "{e}");
    }

    #[test]
    fn config_rejects_empty_reply() {
        let c = mk(&["x"], &["x"], &[("在吗", "   ")]);
        let e = c.validate().expect_err("空回复应被拒绝");
        assert!(e.contains("回复内容是空的"), "{e}");
    }

    #[test]
    fn config_lists_all_problems_at_once() {
        let c = mk(&[], &[], &[]);
        let e = c.validate().expect_err("应该拒绝");
        assert!(e.contains("targets"), "{e}");
        assert!(e.contains("allow"), "{e}");
        assert!(e.contains("一条规则都没有"), "{e}");
    }

    #[test]
    fn config_rejects_group_reply_without_group_target() {
        let mut c = mk(&["wxid_abc"], &["wxid_abc"], &[("a", "1")]);
        c.reply_in_group = true;
        let e = c.validate().expect_err("该配置下群消息永远不会被回复");
        assert!(e.contains("reply_in_group"), "{e}");
    }

    #[test]
    fn config_accepts_group_reply_with_chatroom_target() {
        let mut c = mk(&["123@chatroom"], &["*"], &[("a", "1")]);
        c.reply_in_group = true;
        assert!(c.validate().is_ok(), "{:?}", c.validate());
    }

    #[test]
    fn toml_rejects_unknown_field() {
        let text =
            "targets = [\"x\"]\nallow = [\"x\"]\nreply_in_grup = true\n[keywords]\n\"a\" = \"1\"\n";
        let e = toml::from_str::<BotConfig>(text).expect_err("拼错的字段必须报错");
        let msg = e.to_string();
        assert!(msg.contains("reply_in_grup"), "{msg}");
    }

    #[test]
    fn parse_rejects_misplaced_fallback() {
        let body = "targets = [\"x\"]\nallow = [\"x\"]\n[keywords]\n\"a\" = \"1\"\n[contains]\n\"b\" = \"2\"\nfallback = \"兜底\"\n";
        let e = BotConfig::parse(body).expect_err("fallback 写错位置必须拒绝");
        assert!(e.contains("fallback"), "{e}");
        assert!(e.contains("顶层键"), "{e}");
    }

    #[test]
    fn parse_accepts_valid_text() {
        let body = "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\nfallback = \"嗯\"\n[keywords]\n\"在吗\" = \"在的\"\n";
        let c = BotConfig::parse(body).expect("应当通过");
        assert_eq!(c.keywords.get("在吗").unwrap(), "在的");
        assert_eq!(c.fallback.as_deref(), Some("嗯"));
    }

    #[test]
    fn parse_rejects_bad_toml_syntax() {
        // GUI 编辑界面会拿各种半成品来校验，不能 panic
        assert!(BotConfig::parse("targets = [").is_err());
        assert!(BotConfig::parse("").is_err());
    }

    /// 会话级覆盖：没写的继承全局，写了的（包括显式 false）覆盖全局。
    #[test]
    fn session_overrides_inherit_or_override_per_field() {
        let body = r#"
targets = ["wxid_a", "wxid_b", "123@chatroom"]
allow = ["*"]
draft_mode = true
reply_in_group = true
reply_in_group_only_at = true
reply_in_group_on_name = false
group_cooldown_secs = 10
human_takeover_secs = 60
ignore_senders = ["wxid_robot"]
fallback = "全局兜底"

[sessions."wxid_a"]
draft_mode = false
reply_in_group_only_at = false
reply_in_group_on_name = true
group_cooldown_secs = 3
human_takeover_secs = 0
ignore_senders = []

[sessions."wxid_b".keywords]
"在吗" = "在的"
"#;
        let c = BotConfig::parse(body).expect("会话覆盖配置应当合法");

        assert!(!c.draft_mode_for("wxid_a"), "显式 false 必须覆盖全局 true");
        assert!(c.draft_mode_for("wxid_b"), "没写就继承全局");
        assert!(c.draft_mode_for("wxid_unknown"), "未配置的会话继承全局");
        assert!(c.reply_in_group_for("wxid_a"), "没写的字段继承");
        assert!(!c.reply_in_group_only_at_for("wxid_a"));
        assert!(c.reply_in_group_only_at_for("wxid_b"));
        assert!(c.reply_in_group_on_name_for("wxid_a"));
        assert!(!c.reply_in_group_on_name_for("wxid_b"));
        assert_eq!(c.group_cooldown_secs_for("wxid_a"), 3);
        assert_eq!(c.group_cooldown_secs_for("wxid_b"), 10);
        assert_eq!(c.human_takeover_secs_for("wxid_a"), 0, "0 覆盖也要生效");
        assert_eq!(c.human_takeover_secs_for("wxid_b"), 60);
        assert!(
            c.ignore_senders_for("wxid_a").is_empty(),
            "会话写了空列表应当整表替换成空"
        );
        assert_eq!(
            c.ignore_senders_for("wxid_b"),
            &["wxid_robot".to_string()],
            "没写就继承全局"
        );
    }

    /// 会话级关键词/回复校验与全局同一标准，错误信息要带上是哪个会话。
    #[test]
    fn session_validation_rejects_empty_rules_and_fallbacks() {
        let mk_body = |extra: &str| {
            format!(
                "targets = [\"wxid_a\"]\nallow = [\"*\"]\nfallback = \"全局\"\n[sessions.\"wxid_a\"]\n{extra}"
            )
        };

        let e = BotConfig::parse(&mk_body("[sessions.\"wxid_a\".keywords]\n\"\" = \"x\"\n"))
            .expect_err("会话空关键词必须拒绝");
        assert!(e.contains("wxid_a") && e.contains("空关键词"), "{e}");

        let e = BotConfig::parse(&mk_body("fallback = \"   \"\n")).expect_err("会话空兜底必须拒绝");
        assert!(e.contains("wxid_a") && e.contains("fallback"), "{e}");

        let e = BotConfig::parse(&mk_body("fallbacks = [\"\", \" \"]\n"))
            .expect_err("会话 fallbacks 全空必须拒绝");
        assert!(e.contains("wxid_a") && e.contains("fallbacks"), "{e}");

        let e = BotConfig::parse(&mk_body("fallbacks = []\n"))
            .expect_err("会话空 fallbacks 列表必须拒绝");
        assert!(e.contains("fallbacks"), "{e}");
    }

    /// 会话里拼错字段名必须报错（deny_unknown_fields 同样作用于会话块）。
    #[test]
    fn session_unknown_field_is_rejected() {
        let body = "targets = [\"wxid_a\"]\nallow = [\"*\"]\nfallback = \"x\"\n[sessions.\"wxid_a\"]\ndraft_mod = true\n";
        let e = BotConfig::parse(body).expect_err("会话字段拼错必须拒绝");
        assert!(e.contains("draft_mod"), "{e}");
    }

    /// 会话人设覆盖依赖全局 [llm]；没有 [llm] 段时静默不生效不可接受。
    #[test]
    fn session_persona_without_llm_is_rejected() {
        let body = "targets = [\"wxid_a\"]\nallow = [\"*\"]\nfallback = \"x\"\n[sessions.\"wxid_a\"]\nsystem_prompt = \"你是小助手\"\n";
        let e = BotConfig::parse(body).expect_err("没有 [llm] 时人设覆盖必须拒绝");
        assert!(e.contains("wxid_a") && e.contains("llm"), "{e}");
    }

    /// 只给会话配规则是合法用法，不能误报「一条规则都没有」。
    #[test]
    fn session_only_rules_pass_global_no_rules_check() {
        let body = "targets = [\"wxid_a\"]\nallow = [\"*\"]\n[sessions.\"wxid_a\"]\nfallback = \"只回这个会话\"\n";
        assert!(
            BotConfig::parse(body).is_ok(),
            "{:?}",
            BotConfig::parse(body)
        );

        let body2 = "targets = [\"wxid_a\"]\nallow = [\"*\"]\n[sessions.\"wxid_a\".keywords]\n\"在吗\" = \"在的\"\n";
        assert!(
            BotConfig::parse(body2).is_ok(),
            "{:?}",
            BotConfig::parse(body2)
        );
    }

    /// 空会话键是笔误/无效配置，必须拦下。
    #[test]
    fn empty_session_key_is_rejected() {
        let body = "targets = [\"wxid_a\"]\nallow = [\"*\"]\nfallback = \"x\"\n[sessions.\"\"]\ndraft_mode = true\n";
        let e = BotConfig::parse(body).expect_err("空会话键必须拒绝");
        assert!(e.contains("sessions"), "{e}");
    }
}

#[cfg(test)]
mod mcp_section_tests {
    use super::*;

    #[test]
    fn mcp_section_defaults_off_and_parses_explicit_opt_in() {
        assert!(!BotConfig::default().mcp.enable_uia_write);
        let text = "targets=[]\nallow=[]\n[mcp]\nenable_uia_write = true\n";
        let host = BotConfig::parse_host(text).unwrap();
        assert!(host.mcp.enable_uia_write);
        let bad = "targets=[]\nallow=[]\n[mcp]\nunknown_flag = true\n";
        assert!(BotConfig::parse_host(bad).is_err());
    }
}
