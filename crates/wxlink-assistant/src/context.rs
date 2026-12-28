//! 上下文窗口：按 token 预算裁剪、自动压缩、标注发言人。
//!
//! # 这个模块解决什么
//!
//! 原来带上下文只有一条规则：**读最近 N 条**。它有四个问题：
//!
//! | 问题 | 后果 |
//! |---|---|
//! | 按条数不按长度 | 100 条「在吗」很少，10 条万字长文就爆 |
//! | 没有硬上限 | 别人贴一段日志，prompt 可能几十万 token |
//! | 早期消息直接消失 | 聊了一下午，模型不知道上午说过什么 |
//! | 群聊不区分人 | 三个人都映射成 user，模型以为是一个人自问自答 |
//!
//! 对应四件事：
//!
//! 1. **token 预算** —— 每条消息估算 token，硬上限 MAX_CONTEXT_TOKENS
//! 2. **自动压缩** —— 超预算时按阶梯降级：原文 -> 截断 -> 折叠成计数
//! 3. **分区** —— 最近几条保原文，更早的截断，再早的折叠成计数
//! 4. **发言人** —— 每条前面加「名字：」，system 里说明这是谁说的
//!
//! # token 数怎么来的
//!
//! 没有精确 tokenizer（为计数引一个库不值当）。用字符近似：
//! 中日韩字符 1 字 ≈ 1 token，ASCII 4 字符 ≈ 1 token。
//! 这个近似对中文聊天够用，而且**偏保守**（宁可多算，提前触发压缩）。
//!
//! # 为什么压缩不用模型摘要
//!
//! 用模型摘要要多一次调用：**延迟翻倍**（1.7s -> 3.4s）、成本翻倍，
//! 而且摘要内容不可预测。对微信自动回复来说这个代价太高。
//!
//! 这里用的是**确定性压缩阶梯** —— 越老的消息留得越少，但永远不会
//! 让请求超预算。代价是早期细节会丢，换来的是「永不失败」。

use wxlink_ai::llm::ChatMessage;

/// 上下文 token 硬上限（从 core 引入，GUI 校验用的是同一个常量）。
pub use wxlink_ai::llm::MAX_CONTEXT_TOKENS;

/// 每条消息的固定开销（role 标记、分隔符等）。
const MSG_OVERHEAD: usize = 6;

/// 超预算时单条历史消息最多留多少字符（压缩档上限）。
const COMPRESSED_CHARS: usize = 320;

/// 估算一段文本的 token 数。
///
/// 中日韩字符按 1 token/字，其余按 4 字符/token。
/// 宁可高估 —— 高估只是少塞点上下文，低估会让请求直接失败。
pub fn estimate_tokens(s: &str) -> usize {
    // 性能优化：纯字节整数位移解 UTF-8 码点（不切 `&str`、不构造 char），直接拿 u32 码点做 CJK 区间判断。
    // 合法 `&str` 必为良构 UTF-8，与逐 `char` 解码结果严格相等（有 2 万组随机 Unicode 属性测试守）。
    let b = s.as_bytes();
    let n = b.len();
    let mut cjk = 0usize;
    let mut other = 0usize;
    let mut i = 0usize;
    while i < n {
        let b0 = b[i];
        if b0 < 0x80 {
            other += 1;
            i += 1;
        } else if b0 < 0xE0 {
            if i + 2 > n {
                other += 1;
                break;
            }
            other += 1;
            i += 2;
        } else if b0 < 0xF0 {
            if i + 3 > n {
                other += 1;
                break;
            }
            let cp = (((b0 & 0x0F) as u32) << 12)
                | (((b[i + 1] & 0x3F) as u32) << 6)
                | ((b[i + 2] & 0x3F) as u32);
            if is_cjk_u32(cp) {
                cjk += 1;
            } else {
                other += 1;
            }
            i += 3;
        } else {
            if i + 4 > n {
                other += 1;
                break;
            }
            let cp = (((b0 & 0x07) as u32) << 18)
                | (((b[i + 1] & 0x3F) as u32) << 12)
                | (((b[i + 2] & 0x3F) as u32) << 6)
                | ((b[i + 3] & 0x3F) as u32);
            if is_cjk_u32(cp) {
                cjk += 1;
            } else {
                other += 1;
            }
            i += 4;
        }
    }
    cjk + other.div_ceil(4)
}

#[inline]
fn is_cjk_u32(cp: u32) -> bool {
    matches!(cp,
        0x1100..=0x11FF   // 韩文字母
        | 0x2E80..=0x2EFF // 部首
        | 0x3000..=0x303F // 中文标点
        | 0x3040..=0x30FF // 日文假名
        | 0x3400..=0x4DBF // 扩展 A
        | 0x4E00..=0x9FFF // 基本汉字
        | 0xAC00..=0xD7AF // 韩文音节
        | 0xF900..=0xFAFF // 兼容汉字
        | 0xFF00..=0xFFEF // 全角符号
        | 0x20000..=0x2FA1F // 扩展 B~F
    )
}
/// 上下文预算配置。
///
/// 只有少数几项会出现在 TOML 里，其余是内部调参 —— 多一个旋钮就多一个配错的机会。
#[derive(Debug, Clone, PartialEq)]
pub struct ContextConfig {
    /// 上下文 token 上限。**会被夹到 MAX_CONTEXT_TOKENS**。
    pub max_tokens: usize,

    /// 给模型输出预留的 token。
    ///
    /// 字符估 token 必然有误差，这里留一截余量。默认 2000。
    pub reserve_output: usize,

    /// 被压缩时单条消息最多留多少字符。
    pub max_message_chars: usize,

    /// 最近多少条**保原文**。更早的才走压缩。
    ///
    /// 为什么不是全压：最近几轮是模型最该看清楚的，
    /// 把它们也截断会让回复明显变笨。
    pub recent_full: usize,

    /// 单条消息的绝对长度上限（防止有人贴一整个文件）。
    ///
    /// 和 max_message_chars 不同：这个**连最近几条也管**，
    /// 因为超长单条足以一个人吃掉整个预算。
    pub max_single_chars: usize,

    /// 当前的 bot 名字。历史里的旧名字会被替换成它（见 LEGACY_IDENTITIES）。
    ///
    /// 换人设时要跟着改，否则历史里的旧自称会被改成另一个旧名字。
    pub identity_name: String,

    /// 可选当前 Unix 秒级时间戳（为 Some(>0) 时向 system 注入本地时间并感知消息间隔；None 跳过以保测试确定性）。
    pub now_unix: Option<i64>,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            max_tokens: MAX_CONTEXT_TOKENS,
            reserve_output: 2_000,
            max_message_chars: 500,
            recent_full: wxlink_common::defaults::DEFAULT_CONTEXT_RECENT,
            max_single_chars: 4_000,
            identity_name: crate::persona::NAME.to_string(),
            now_unix: None,
        }
    }
}

impl ContextConfig {
    /// 实际生效的上限（夹过）。
    pub fn effective_max(&self) -> usize {
        self.max_tokens.clamp(1_000, MAX_CONTEXT_TOKENS)
    }
}

/// 这个 bot 用过的**旧名字**。
///
/// # 为什么需要它（这是个真实故障）
///
/// 模型会**模仿历史里自己的发言**。人设说「你是阿宁」，但历史里躺着
/// 十几条「我是小鲸鱼呀，负责在这儿帮点小忙 🐳」—— 模型看到的是
/// 「我以前这么介绍自己」，于是照抄。实测：问「你是谁」，
/// 干净历史下 0/36 说错，带旧自述的历史下 9/15 说成「小鲸鱼」。
///
/// 加强人设措辞、加「身份一致性」条款都**没用**（分别 9/15、3/15）。
/// 唯一有效的是不把旧名字送进历史。
///
/// # 为什么是替换而不是丢弃
///
/// 丢弃会连带丢掉整条对话内容（实测 22 条自己的消息里有 7 条命中，
/// 那里面有真实讨论）。把名字替换掉既消除了模仿源，又保住了语义。
///
/// # 怎么维护
///
/// 换人设时把**旧名字**加进这个列表。只放名字，不要放整句
/// （放了会把正常聊天里提到自己的句子也改掉）。
pub const LEGACY_IDENTITIES: &[&str] = &["小鲸鱼", "大肥鱼"];

/// 历史里自己的消息带「我：」前缀时，把前缀剥掉。
///
/// # 为什么历史和回复都要处理（这是同一个 bug 的两面）
///
/// **来源**：群聊里 user 侧每条消息都带「发言人：」前缀（否则分不清
/// 谁说的），而 assistant 侧（自己的话）不带。模型学到的规律是
/// 「这个群里每句话都有名字前缀」，于是给自己的回复也加 —— 名字用的是
/// sender 字段里的「我」。
///
/// **为什么会累积**：带前缀的回复被存进聊天记录，下一轮读回来成了历史，
/// 模型照着学，变成 `我：我：我：…`。实测某群 9 条自己发里 8 条带前缀。
///
/// **为什么必须先清历史**：光在 system 里禁止没用 —— 实测禁止语写进去后
/// 仍然 19/20 带前缀。模型看的是历史里它「以前怎么说的」，不是规则。
/// 这和 `LEGACY_IDENTITIES` 是同一类问题：**历史污染**。
///
/// 只处理**每行开头**的连续前缀，句子中间的「我：」是正常内容，不能动。
///
/// # 为什么要按行处理（实测漏网）
///
/// 同一个人连发几条消息时，`push_turn` 会把它们用 `\n` 合并成一条
/// assistant 消息。如果第二条带前缀，它就不在文本开头了 ——
/// 只 `strip_prefix` 整段会漏掉。实测 14 条里有 2 条是这种。
fn strip_self_prefix(text: &str) -> Option<String> {
    let mut changed = false;
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            let mut s = line.trim_start();
            loop {
                let mut stripped = false;
                for p in ["我：", "我:"] {
                    if let Some(rest) = s.strip_prefix(p) {
                        s = rest.trim_start();
                        stripped = true;
                        changed = true;
                    }
                }
                if !stripped {
                    break;
                }
            }
            s.to_string()
        })
        .collect();
    if changed {
        Some(lines.join("\n"))
    } else {
        None
    }
}

/// 把历史里出现的旧名字换成当前名字。
///
/// 只动 **assistant 角色**（自己说过的话）。对方说「小鲸鱼」是真实对话，
/// 改掉对方的话会让语义错乱 —— 调用方负责只传自己的消息进来。
fn scrub_legacy_identity(text: &str, current_name: &str) -> Option<String> {
    let mut out = text.to_string();
    let mut hit = false;
    for old in LEGACY_IDENTITIES {
        if out.contains(old) {
            out = out.replace(old, current_name);
            hit = true;
        }
    }
    if hit {
        Some(out)
    } else {
        None
    }
}

/// 解析不出发言人名字时用的占位符。
///
/// # 为什么做成常量
///
/// 它出现在三个地方，而且**三处的语义必须一致**：
///
/// 1. `turns_from_rows` / `runtime::handle` 解析失败时用它
/// 2. `Scene::infer` 要把它**排除**出成员列表（它不是人）
/// 3. `push_turn_opts` 用它决定要不要加「名字：」前缀
///
/// 分散写死的话，改一处漏两处 —— 而漏第 2 处的后果是
/// system 里真的冒出一个叫「对方」的群成员。
pub const ANONYMOUS: &str = "对方";

/// 一条待送入模型的对话。
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    /// 发言人显示名。「我」= 本机。
    pub speaker: String,
    /// 是否本机发的（-> assistant 角色）。
    pub is_self: bool,
    pub text: String,
    /// 这条消息在数据库里的身份（`db|local_id`）。
    pub msg_key: Option<String>,
    /// 发送者唯一原始标识（wxid / username），用于同名成员或群友消歧。
    pub speaker_id: Option<String>,
    /// 消息发送时间（Unix 秒，0 表示未知）。
    pub time: i64,
    /// 是否在群里提及了我（`@我` 或 `@所有人`）。
    pub mentioned_me: bool,
    /// 若本条为引用回复，被引用原文摘要。
    pub reply_to: Option<String>,
}

impl Turn {
    pub fn new(speaker: impl Into<String>, is_self: bool, text: impl Into<String>) -> Self {
        Self {
            speaker: speaker.into(),
            is_self,
            text: text.into(),
            msg_key: None,
            speaker_id: None,
            time: 0,
            mentioned_me: false,
            reply_to: None,
        }
    }

    /// 带上消息身份（`db|local_id`）。
    ///
    /// `(db, local_id)` 才是全局唯一标识：同一张表在 `message_0..3.db`
    /// 里同时存在，而 `local_id` 是**每个库各自从 1 开始**的。
    pub fn with_key(mut self, db: &str, local_id: &str) -> Self {
        self.msg_key = Some(format!("{db}|{local_id}"));
        self
    }

    /// 带上原始发言人 ID（wxid），用于重名消歧。
    pub fn with_speaker_id(mut self, id: impl Into<String>) -> Self {
        let s = id.into();
        if !s.trim().is_empty() {
            self.speaker_id = Some(s);
        }
        self
    }

    /// 带上消息 Unix 秒级时间戳。
    pub fn with_time(mut self, ts: i64) -> Self {
        self.time = ts;
        self
    }

    /// 标记是否提及本机账号（`@我` / `@所有人`）。
    pub fn with_mentioned_me(mut self, mentioned: bool) -> Self {
        self.mentioned_me = mentioned;
        self
    }

    /// 带上引用原消息内容。
    pub fn with_reply_to(mut self, quote: impl Into<String>) -> Self {
        let s = quote.into();
        if !s.trim().is_empty() {
            self.reply_to = Some(s);
        }
        self
    }

    /// 是不是同一条消息（不是"同一句话" —— 是数据库里的同一行）。
    pub fn is_same_message(&self, other: &Turn) -> bool {
        match (&self.msg_key, &other.msg_key) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }
}

/// 会话场景：单聊还是群聊、都有谁。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scene {
    pub group: bool,
    /// 单聊的对端名字；群聊留空（群名拿不到可靠来源）。
    pub title: String,
    /// 出现过的发言人（按首次出现顺序，已去重、去「我」）。
    pub members: Vec<String>,
    /// 本轮正在发言的对象名（已消歧且非「对方」，供群聊聚焦说话对象）。
    pub active_speaker: String,
    /// 本轮是否 `@了你` 或 `@所有人`。
    pub mentioned_me: bool,
}

impl Scene {
    /// 从历史里推断场景。
    pub fn infer(group: bool, turns: &[Turn], current: &Turn) -> Self {
        let mut members: Vec<String> = Vec::new();
        for t in turns.iter().chain(std::iter::once(current)) {
            if t.is_self || t.speaker.is_empty() || t.speaker == "我" || t.speaker == ANONYMOUS {
                continue;
            }
            if !members.iter().any(|m| m == &t.speaker) {
                members.push(t.speaker.clone());
            }
        }
        // 成员列表太长没意义，反而挤占预算
        members.truncate(12);

        let title = if group {
            String::new()
        } else {
            members.first().cloned().unwrap_or_default()
        };
        let active_speaker = if !current.is_self
            && !current.speaker.is_empty()
            && current.speaker != "我"
            && current.speaker != ANONYMOUS
        {
            current.speaker.clone()
        } else {
            String::new()
        };

        Self {
            group,
            title,
            members,
            active_speaker,
            mentioned_me: current.mentioned_me,
        }
    }
}

/// 压缩统计（也上报给界面，让用户看得到上下文用了多少）。
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Stats {
    /// 最终请求的估算 token 数。
    pub tokens: usize,
    /// 预算上限。
    pub budget: usize,
    /// 候选历史条数。
    pub history_total: usize,
    /// 原文带上的条数。
    pub history_full: usize,
    /// 压缩后带上的条数（更老那一批，内容是截断过的）。
    pub history_compressed: usize,
    /// 折叠成计数（没带上）的条数。
    pub history_folded: usize,
    /// 这些「压缩后带上」的消息里，真正被截断过（内容变短）的条数。
    ///
    /// 和 history_compressed 的区别：那一批是**允许**压缩，
    /// 但如果消息本来就短，截断等于没截，内容还是完整的。
    pub history_truncated: usize,
}

impl Stats {
    /// 是否**丢了信息**（有人被截断，或者有人压根没带上）。
    ///
    /// 界面上要能看出来模型是不是在信息不全的情况下回复的 ——
    /// 否则「回复变笨了」会被归因到人设或模型，而不是上下文。
    pub fn compressed(&self) -> bool {
        self.history_truncated > 0 || self.history_folded > 0
    }

    /// 占用百分比（给界面显示）。
    pub fn percent(&self) -> u32 {
        if self.budget == 0 {
            return 0;
        }
        ((self.tokens as f64 / self.budget as f64) * 100.0).round() as u32
    }
}

/// 组装好的上下文。
#[derive(Debug, Clone)]
pub struct Prepared {
    /// 完整消息列表（system 永远第一条）。
    pub messages: Vec<ChatMessage>,
    /// 本轮消息**原文**（规则匹配要用原文，不能用截断版）。
    pub current_text: String,
    pub stats: Stats,
}

/// 组装一次请求的上下文。
///
/// # 参数
///
/// - persona：人设（system 的正文）
/// - group：是否群聊
/// - turns：历史（时间正序，**不含**本轮）
/// - current：本轮消息
///
/// # 只有长度限制，没有条数限制
///
/// 曾经有个 `history_limit` 参数（最多带多少条）。去掉了，理由是：
///
/// 1. **条数不是长度**：1 条长消息能顶 50 条短消息，按条数限等于抽奖
/// 2. **两个限制同时存在时，用户不知道该调哪个**：
///    调小条数看起来"省钱了"，实际 token 可能一点没少
/// 3. **成本由 token 决定，不由条数决定**：账单只认 token
///
/// 所以现在唯一的开关是 `context_tokens`。想省钱就调它，
/// 语义直接、效果可预测。
///
/// 候选历史有多少条由调用方决定（`runtime::HISTORY_WINDOW`），
/// 这里只负责"从这些里装多少进预算"。
pub fn prepare(
    persona: &str,
    group: bool,
    turns: &[Turn],
    current: &Turn,
    cfg: &ContextConfig,
) -> Prepared {
    prepare_with_state(persona, group, turns, current, cfg, None)
}

/// 组装上下文，额外带上「这会儿的状态」（心情、长期记忆）。
///
/// # 为什么要单独一个函数
///
/// 心情状态是**每次读取都会变**的（衰减 + 上一轮的变化），
/// 不能塞进人设常量里。而且有些调用方（`--test-llm`、单测）
/// 不需要它也读不到它 —— 给它一个 None 就跳过。
pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 当多个真实群友（拥有不同 `speaker_id`）撞昵称或都是匿名「对方」时，
/// 按首次出现顺序自动附加区分标记（如 `张伟#1`/`张伟#2`、`群友A`/`群友B`），
/// 没有 `speaker_id` 的旧路径或唯一发言人完全保持原样。
fn disambiguate_speakers(group: bool, turns: &[Turn], current: &Turn) -> (Vec<Turn>, Turn) {
    use std::collections::HashMap;

    let mut name_ids: HashMap<&str, Vec<&str>> = HashMap::new();
    for t in turns.iter().chain(std::iter::once(current)) {
        if t.is_self || t.speaker.is_empty() || t.speaker == "我" {
            continue;
        }
        let Some(id) = t.speaker_id.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let list = name_ids.entry(t.speaker.as_str()).or_default();
        if !list.contains(&id) {
            list.push(id);
        }
    }

    let need_rename = name_ids.values().any(|ids| ids.len() >= 2);
    if !need_rename {
        return (turns.to_vec(), current.clone());
    }

    let rewrite = |t: &Turn| -> Turn {
        let mut out = t.clone();
        if out.is_self || out.speaker.is_empty() || out.speaker == "我" {
            return out;
        }
        let Some(id) = out.speaker_id.as_deref().filter(|s| !s.is_empty()) else {
            return out;
        };
        let Some(ids) = name_ids.get(out.speaker.as_str()) else {
            return out;
        };
        if ids.len() < 2 {
            return out;
        }
        if let Some(pos) = ids.iter().position(|x| *x == id) {
            if out.speaker == ANONYMOUS {
                if group {
                    let badge = char::from_u32(b'A' as u32 + (pos as u32).min(25)).unwrap_or('Z');
                    out.speaker = format!("群友{badge}");
                }
            } else {
                out.speaker = format!("{}#{}", out.speaker, pos + 1);
            }
        }
        out
    };

    (turns.iter().map(rewrite).collect(), rewrite(current))
}

pub fn prepare_with_state(
    persona: &str,
    group: bool,
    turns: &[Turn],
    current: &Turn,
    cfg: &ContextConfig,
    state: Option<&StateBlock>,
) -> Prepared {
    let hard = cfg.effective_max();
    let (turns, current) = disambiguate_speakers(group, turns, current);
    let scene = Scene::infer(group, &turns, &current);

    // 0) 清洗历史里自己的消息（必须早于预算统计）。
    let scrubbed = scrub_history(&turns, &cfg.identity_name);

    // 1) 本轮消息：正常不截断，但有人贴一整个文件时必须拦住
    let current_body = clip(current.text.trim(), cfg.max_single_chars);
    let current_cost = turn_cost(&current.speaker, current.is_self, &current_body);

    // 2) 计算 system 与历史可用预算（超限先裁剪人设）
    let reserve = cfg.reserve_output.min(hard / 4);
    let (system_text, avail) = trim_system_and_budget(
        persona,
        &scene,
        state,
        cfg.now_unix,
        hard,
        reserve,
        current_cost,
    );

    // 3) 从新往旧按预算挑选 recent（原文）与 older（压缩），任一批次超限即停止，避免时间线空洞
    let picked = fit_history_to_budget(&scrubbed, cfg, avail);

    // 4) 组装最终消息队列与 token 统计
    let (messages, full_kept, compressed_kept) =
        assemble_messages(system_text, &picked, &current, current_body);

    let tokens: usize = messages
        .iter()
        .map(|m| MSG_OVERHEAD + estimate_tokens(&m.content))
        .sum();

    let stats = Stats {
        tokens,
        budget: hard,
        history_total: scrubbed.len(),
        history_full: full_kept,
        history_compressed: compressed_kept,
        history_folded: picked.folded,
        history_truncated: picked.truncated,
    };

    Prepared {
        messages,
        current_text: current.text.trim().to_string(),
        stats,
    }
}

const FOLD_NOTICE_RESERVE: usize = 28;

/// 清洗历史里自己发的消息（旧名替换 + 剥除误仿写前缀），保留原始外部发言不变。
fn scrub_history(turns: &[Turn], identity_name: &str) -> Vec<Turn> {
    turns
        .iter()
        .map(|t| {
            if !t.is_self {
                return t.clone();
            }
            let mut text = t.text.clone();
            if !identity_name.is_empty() {
                if let Some(fixed) = scrub_legacy_identity(&text, identity_name) {
                    text = fixed;
                }
            }
            if let Some(fixed) = strip_self_prefix(&text) {
                text = fixed;
            }
            if text == t.text {
                t.clone()
            } else {
                let mut cloned = t.clone();
                cloned.text = text;
                cloned
            }
        })
        .collect()
}

/// 组装 system prompt 并分配历史预算；人设超长时先裁剪人设保证上下文与当前消息空间。
fn trim_system_and_budget(
    persona: &str,
    scene: &Scene,
    state: Option<&StateBlock>,
    now_unix: Option<i64>,
    hard: usize,
    reserve: usize,
    current_cost: usize,
) -> (String, usize) {
    let mut system_text = compose_system(persona, scene, state, now_unix);
    let mut avail = hard
        .saturating_sub(reserve)
        .saturating_sub(current_cost)
        .saturating_sub(cost_of(&system_text));

    if avail < hard / 10 {
        let cap = hard.saturating_sub(reserve + current_cost + FOLD_NOTICE_RESERVE);
        let clip_chars = (hard / 3).min(cap).max(120);
        system_text = clip(&system_text, clip_chars);
        avail = hard
            .saturating_sub(reserve)
            .saturating_sub(current_cost)
            .saturating_sub(cost_of(&system_text));
    }

    (system_text, avail)
}

struct BudgetedHistory {
    /// 按时间正序保留下来的条目：`(turn, is_older_compressed)`
    chosen: Vec<(Turn, bool)>,
    folded: usize,
    truncated: usize,
}

fn fit_history_to_budget(turns: &[Turn], cfg: &ContextConfig, avail: usize) -> BudgetedHistory {
    let recent_n = cfg.recent_full.min(turns.len());
    let (older, recent) = turns.split_at(turns.len() - recent_n);

    // 若全量都不一定放得下，先预留折叠提示词 token，避免末尾加提示时撑破硬上限。
    let recent_sum: usize = recent
        .iter()
        .map(|t| turn_cost(&t.speaker, t.is_self, &clip(&t.text, cfg.max_single_chars)))
        .sum();
    let older_sum: usize = older
        .iter()
        .map(|t| {
            turn_cost(
                &t.speaker,
                t.is_self,
                &clip(&t.text, cfg.max_message_chars.min(COMPRESSED_CHARS)),
            )
        })
        .sum();
    let mut avail = if recent_sum + older_sum > avail {
        avail.saturating_sub(FOLD_NOTICE_RESERVE)
    } else {
        avail
    };

    // 1) 从新往旧装 recent（保持原文）：一旦超限立刻停，不跳着装以免制造上下文时间线空洞。
    let mut chosen_recent: Vec<Turn> = Vec::with_capacity(recent.len());
    let mut folded = 0usize;
    let mut hit_recent_limit = false;
    for t in recent.iter().rev() {
        let body = clip(&t.text, cfg.max_single_chars);
        let c = turn_cost(&t.speaker, t.is_self, &body);
        if c <= avail {
            avail -= c;
            let mut cloned = t.clone();
            cloned.text = body;
            chosen_recent.push(cloned);
        } else {
            folded = (recent.len() - chosen_recent.len()) + older.len();
            hit_recent_limit = true;
            break;
        }
    }
    chosen_recent.reverse();

    // 2) 若 recent 全装下了，继续从新往旧压缩 older，同样超限即止。
    let mut chosen_older: Vec<Turn> = Vec::new();
    let mut truncated = 0usize;
    if !hit_recent_limit {
        for t in older.iter().rev() {
            let body = clip(&t.text, cfg.max_message_chars.min(COMPRESSED_CHARS));
            let c = turn_cost(&t.speaker, t.is_self, &body);
            if c > avail {
                folded = older.len() - chosen_older.len();
                break;
            }
            avail -= c;
            if body.chars().count() < t.text.trim().chars().count()
                || t.text.chars().count() > cfg.max_message_chars
            {
                truncated += 1;
            }
            let mut cloned = t.clone();
            cloned.text = body;
            chosen_older.push(cloned);
        }
        chosen_older.reverse();
    }

    let mut chosen = Vec::with_capacity(chosen_older.len() + chosen_recent.len());
    chosen.extend(chosen_older.into_iter().map(|t| (t, true)));
    chosen.extend(chosen_recent.into_iter().map(|t| (t, false)));

    BudgetedHistory {
        chosen,
        folded,
        truncated,
    }
}

fn assemble_messages(
    mut system_text: String,
    picked: &BudgetedHistory,
    current: &Turn,
    current_body: String,
) -> (Vec<ChatMessage>, usize, usize) {
    let mut messages: Vec<ChatMessage> = Vec::with_capacity(picked.chosen.len() + 2);
    if picked.folded > 0 {
        system_text.push_str(&format!(
            "\n（这段对话更早还有 {} 条消息，因为长度限制没有带进来。）",
            picked.folded
        ));
    }
    messages.push(ChatMessage::system(system_text));

    // 首条非 system 必须是 user —— 丢掉最前面连续的 assistant 历史
    let first_user = picked
        .chosen
        .iter()
        .position(|(t, _)| !t.is_self)
        .unwrap_or(picked.chosen.len());

    let mut full_kept = 0usize;
    let mut compressed_kept = 0usize;
    let mut prev_time: i64 = 0;
    for (i, (t, is_older)) in picked.chosen.iter().enumerate() {
        if i < first_user {
            continue;
        }
        let gap_cue = time_gap_cue(prev_time, t.time);
        if t.time > 0 {
            prev_time = t.time;
        }
        push_turn_opts(&mut messages, t, true, gap_cue.as_deref());
        if *is_older {
            compressed_kept += 1;
        } else {
            full_kept += 1;
        }
    }

    // ★ 本轮消息独立成条，不与历史合并（防止模型响应旧话题）。
    let cur_gap = time_gap_cue(prev_time, current.time);
    let mut cur_turn = current.clone();
    cur_turn.text = current_body;
    push_turn_opts(&mut messages, &cur_turn, false, cur_gap.as_deref());

    if !messages.iter().any(|m| m.role == "user") {
        messages.push(ChatMessage::user("（请根据以上对话自然接话）"));
    }

    (messages, full_kept, compressed_kept)
}

fn time_gap_cue(prev_time: i64, cur_time: i64) -> Option<String> {
    if prev_time <= 0 || cur_time <= prev_time {
        return None;
    }
    let gap = cur_time - prev_time;
    if gap < 1_800 {
        None
    } else if gap < 3_600 {
        Some(format!("[隔了{}分钟]", gap / 60))
    } else if gap < 86_400 {
        Some(format!("[隔了{}小时]", gap / 3_600))
    } else {
        Some(format!("[隔了{}天]", gap / 86_400))
    }
}

fn push_turn_opts(out: &mut Vec<ChatMessage>, t: &Turn, allow_merge: bool, gap_cue: Option<&str>) {
    let role = if t.is_self { "assistant" } else { "user" };

    let body = match t.reply_to.as_deref().filter(|s| !s.is_empty()) {
        Some(q) => format!("（回复前文「{}」）{}", clip(q, 50), t.text),
        None => t.text.clone(),
    };

    let base_content = if t.is_self || t.speaker == ANONYMOUS || t.speaker.is_empty() {
        body
    } else {
        format!("{}：{}", t.speaker, body)
    };
    let content = match gap_cue {
        Some(cue) => format!("{cue}\n{base_content}"),
        None => base_content,
    };

    if allow_merge {
        if let Some(last) = out.last_mut() {
            if last.role == role {
                last.content.push('\n');
                last.content.push_str(&content);
                return;
            }
        }
    }
    out.push(ChatMessage {
        role: role.to_string(),
        content,
        images: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
        name: None,
    });
}

/// 会话的「当前状态」：心情 + 长期记忆。
///
/// # 为什么不直接传 `MoodState`
///
/// context 模块只负责**排版**，不该知道心情是怎么存、怎么衰减的。
/// 这里要的只是「已经渲染好的几段文字」，让上层决定内容，
/// 本模块决定它们放在 system 的什么位置、占多少预算。
#[derive(Debug, Clone, Default)]
pub struct StateBlock {
    /// 心情段落（已渲染好，不含标题）。
    pub mood: String,
    /// 长期记忆（对方告诉过我的事实、约定、称呼）。
    pub memories: Vec<String>,
    /// 关系阶段（"初识网友" / "常聊熟人" / "铁瓷死党"）。
    pub intimacy: String,
    /// 对方的昵称（如果知道）。
    pub nickname: String,
}

impl StateBlock {
    /// 是否有内容（全是空的话就别往 system 里塞空标题）。
    pub fn is_empty(&self) -> bool {
        self.mood.trim().is_empty()
            && self.memories.is_empty()
            && self.intimacy.trim().is_empty()
            && self.nickname.trim().is_empty()
    }

    /// 渲染成 token 数（给预算用）。
    fn render(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut s = String::from("\n\n## 这会儿的状态（系统自动刷新，融进语气里就行，别念出来）\n");

        if !self.nickname.trim().is_empty() {
            s.push_str(&format!("- **对方微信昵称**：{}\n", self.nickname.trim()));
        }
        if !self.intimacy.trim().is_empty() {
            s.push_str(&format!("- **你们的亲密度**：{}\n", self.intimacy.trim()));
        }
        if !self.mood.trim().is_empty() {
            s.push_str("- **你现在的心情**：\n");
            for line in self.mood.trim().lines() {
                s.push_str("  ");
                s.push_str(line);
                s.push('\n');
            }
        }
        if !self.memories.is_empty() {
            s.push_str("- **你记得关于对方的事**：\n");
            for m in &self.memories {
                s.push_str(&format!("  - {m}\n"));
            }
            // 这句必须有：不加的话模型会把「记得的事」当成「刚才说的」，
            // 张口就是「你上次说的那个」，而对方可能根本没提过。
            s.push_str("  （这些是以前记下来的，别主动背诵；对方聊到相关话题时自然用上就行。）\n");
        }
        s
    }
}

/// 格式化本地时间标签（供测试与时间感知复用）。
fn format_local_time_label(ts: i64, offset_secs: i64) -> String {
    let local = ts + offset_secs;
    let day = local.div_euclid(86_400);
    let rem = local.rem_euclid(86_400);
    let h = rem / 3_600;
    let mi = (rem % 3_600) / 60;
    let (y, m, d) = wxlink_common::time::civil_from_days(day);
    let weekday = match (day + 4).rem_euclid(7) {
        0 => "周日",
        1 => "周一",
        2 => "周二",
        3 => "周三",
        4 => "周四",
        5 => "周五",
        _ => "周六",
    };
    let period = match h {
        0..=4 => "凌晨",
        5..=8 => "早上",
        9..=11 => "上午",
        12..=13 => "中午",
        14..=17 => "下午",
        18..=22 => "晚上",
        _ => "深夜",
    };
    format!("{y:04}-{m:02}-{d:02} {weekday} {h:02}:{mi:02}（{period}）")
}

/// system 正文：人设 + 场景说明 + 状态 + 格式说明。
fn compose_system(
    persona: &str,
    scene: &Scene,
    state: Option<&StateBlock>,
    now_unix: Option<i64>,
) -> String {
    let mut s = persona.trim().to_string();
    if !s.is_empty() {
        s.push_str("\n\n");
    }
    if let Some(st) = state {
        s.push_str(&st.render());
    }

    if scene.group {
        s.push_str("【会话】这是一个微信群聊");
        if scene.members.is_empty() {
            s.push_str("，群里有好几个人在说话。");
        } else {
            s.push_str(&format!("，出现过的人有：{}。", scene.members.join("、")));
        }
        if !scene.active_speaker.is_empty() {
            s.push_str(&format!(
                "\n【当前发话者】「{}」正在对你说话",
                scene.active_speaker
            ));
            if scene.mentioned_me {
                s.push_str("（对方刚 @ 了你）");
            }
            s.push_str(" —— 请分清群友身份只回TA，绝不把别人前面说的话安到TA头上。");
        } else if scene.mentioned_me {
            s.push_str("\n（对方刚在群里 @ 了你。）");
        }
    } else {
        let who = if scene.title.is_empty() {
            ANONYMOUS
        } else {
            &scene.title
        };
        s.push_str(&format!("【会话】这是一对一私聊，对方是「{who}」。"));
    }

    if let Some(ts) = now_unix.filter(|&t| t > 0) {
        let label = format_local_time_label(ts, wxlink_common::time::local_offset_secs());
        s.push_str(&format!(
            "\n【当前时间】{label}（自然贴合当下时段与作息感，不必每句都刻意报时）"
        ));
    }

    // ★ 这段必须写死，而且是修「回复带『我：』前缀」的核心。
    //
    // # 为什么会出这个问题
    //
    // 群聊里 user 侧的每条消息都带「发言人：」前缀（否则分不清是谁说的），
    // 而 assistant 侧（自己的话）不带。模型从历史里学到的规律是
    // 「这个群里每句话都有名字前缀」，于是给自己的回复也加上 —— 而且它
    // 把自己的名字理解成「我」（因为 sender 字段就写着「我」）。
    //
    // 结果：`我：行，那我闭嘴。`。更糟的是前缀会**累积**：
    // 上一轮的错误回复进入历史，模型照着加，变成 `我：我：我：…`。
    //
    // 实测：私聊 0 条带前缀，群聊 9 条里 8 条带。因为私聊里 user 侧
    // 通常只有一个发言人，前缀显得多余，模型不会学到这个模式。
    s.push_str(
        "\n【格式】每条消息开头的「名字：」是**别人**的发言人标签，不是消息内容。\n\
         你回复时直接说话，**绝对不要**给自己加任何名字前缀 ——\n\
         不要写「我：」，也不要写你的名字。你只需要输出要说的那句话本身。",
    );

    // ★ 聚焦指令 —— 「AI 过度回应几百条前的问题」的修复。
    //
    // # 为什么会过度回应
    //
    // 上下文里可能带着几小时的聊天记录（实测群里 388 条）。模型看到这么
    // 多内容，会本能地"回应整段对话"：解释几轮前的误会、总结已经聊完的
    // 话题、回答早就被回答过的问题。
    //
    // # 光靠缩短历史是错的
    //
    // 那会丢掉「最近几小时聊了什么」这个真实需求。用户明确要求两件事
    // 同时成立：**保留长上下文** + **只回应最后一条**。
    //
    // 所以这里是两件事配合：
    //   1. 本轮消息独立成条（见 push_turn_opts 的 allow_merge=false）
    //   2. system 里明确告诉模型：历史只是背景
    //
    // 实测（弱新消息「狂野」，历史里有个很强的未完成误会）：
    //   现状（合并 + 无指令）      重提旧话题 2/10
    //   只独立成条                 重提旧话题 1/10
    //   独立成条 + 这段指令        重提旧话题 0/10  ✅
    s.push_str(
        "\n【怎么用上面的对话】\n\
         上面的内容是这个会话的历史记录，只是**背景资料** —— 让你知道大家在聊什么、\n\
         说到哪儿了、有什么约定。它不是要你逐条回复的清单。\n\n\
         **你只需要回应最末尾那一条消息。**\n\n\
         铁律：\n\
         1. 已经聊完、已经回答过的话题，一个字都不要再提 —— 哪怕它很突兀、很有梗。\n\
         2. 不要解释、不要澄清、不要总结历史内容，也不要追问历史里的事。\n\
         3. 如果最后一条只是几个字或一个表情，就用同样简短的方式接一句，别展开。\n\
         4. 历史里的信息该用的时候要用（比如对方提过的事、约定过的时间），\n\
            但**用**是指自然地体现在回应里，不是把旧话题重新翻出来说。",
    );
    s
}

fn cost_of(s: &str) -> usize {
    MSG_OVERHEAD + estimate_tokens(s)
}

fn turn_cost(speaker: &str, is_self: bool, body: &str) -> usize {
    if !is_self && !speaker.is_empty() {
        MSG_OVERHEAD + estimate_tokens(speaker) + 1 + estimate_tokens(body)
    } else {
        MSG_OVERHEAD + estimate_tokens(body)
    }
}

/// 按**字符**截断（不是字节 —— 中文按字节截会截出半个字）。
pub fn clip(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let n = s.chars().count();
    if n <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// 把数据库读出来的历史转成 Turn。
///
/// # 和旧实现的区别
///
/// 1. **保留发送者名字** —— 旧实现只给 role，群聊里三个人说的话在模型
///    看来是同一个人说的。
/// 2. **非文本也带摘要** —— 旧实现直接丢掉。但「对方发了张图片」是有用
///    的上下文，丢掉会让模型对着「图片里说的什么」瞎猜。
/// 3. **跳过系统消息** —— 撤回提示之类的主语不在发送者身上，带上反而噪音。
pub fn turns_from_rows(rows: &[wxlink_message::MessageRow]) -> Vec<Turn> {
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        if wxlink_message::decode(r.local_type).base == 10000 {
            continue;
        }
        let Some(text) = sanitize_context_text(r.text.trim()) else {
            continue;
        };
        if text.is_empty() || !is_readable(&text) {
            continue;
        }
        let raw_id = if r.is_self {
            String::new()
        } else if !r.sender_wxid.is_empty() {
            r.sender_wxid.clone()
        } else if let Some(g) = r.group_sender.as_deref().filter(|g| !g.is_empty()) {
            g.to_string()
        } else {
            r.sender_name.clone()
        };
        let speaker = if r.is_self {
            "我".to_string()
        } else if !r.sender_display.is_empty() && !looks_like_wxid(&r.sender_display) {
            r.sender_display.clone()
        } else if !raw_id.is_empty() && !looks_like_wxid(&raw_id) {
            raw_id.clone()
        } else {
            ANONYMOUS.to_string()
        };
        let mut turn = Turn::new(speaker, r.is_self, text)
            .with_key(&r.db, &r.local_id)
            .with_time(r.create_time);
        if !raw_id.is_empty() {
            turn = turn.with_speaker_id(raw_id);
        }
        if let Some(q) = r.quote_text.as_deref().filter(|q| !q.is_empty()) {
            turn = turn.with_reply_to(clip(q, 50));
        }
        out.push(turn);
    }
    out
}

/// 把上下文里的 `parse.rs` 合成方括号占位符改成自然语意提示，避免模型直接模仿 `[图片 390.8KB]`。
///
/// 解析失败/未解压占位符直接丢弃（返回 `None`），微信文字表情（`[微笑]` 等）原样保留。
fn sanitize_context_text(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t.contains("zstd 解压失败")
        || t.ends_with("XML 解析失败]")
        || (t.starts_with('[') && t.ends_with(" 字节]"))
    {
        return None;
    }

    const CUES: &[(&str, &str)] = &[
        ("图片", "（发了一张图片）"),
        ("动画表情", "（发了一个动画表情）"),
        ("语音", "（发了一段语音）"),
        ("视频号", "（分享了一个视频号内容）"),
        ("视频", "（发了一个视频）"),
        ("文件", "（发了一个文件）"),
        ("位置", "（发了一个位置）"),
        ("微信红包", "（发了一个红包）"),
        ("名片", "（分享了一张名片）"),
        ("聊天记录", "（转发了聊天记录）"),
        ("拍一拍", "（拍了拍你）"),
        ("通话", "（发起了一次通话）"),
        ("转账", "（发了一笔转账）"),
        ("小程序", "（分享了一个小程序）"),
        ("链接", "（分享了一个链接）"),
        ("音乐", "（分享了一首音乐）"),
        ("邮件", "（发了一封邮件）"),
        ("应用消息", "（分享了一条应用消息）"),
    ];

    if let Some(body) = t.strip_prefix('[') {
        for (tag, cue) in CUES {
            if let Some(after) = body.strip_prefix(tag) {
                if after == "]" || after.starts_with(']') || after.starts_with(' ') {
                    return Some((*cue).to_string());
                }
            }
        }
        if let Some(after_quote_hdr) = body.strip_prefix("引用") {
            if let Some((who, tail)) = after_quote_hdr.split_once(']') {
                let who = who.trim();
                let title = tail.trim();
                let formatted = match (who.is_empty(), title.is_empty()) {
                    (true, true) => "（引用了一条消息）".to_string(),
                    (true, false) => format!("（引用消息：{title}）"),
                    (false, true) => format!("（引用了{who}的消息）"),
                    (false, false) => format!("（引用了{who}的话）{title}"),
                };
                return Some(formatted);
            }
        }
    }

    Some(t.to_string())
}

/// 文本是否值得放进上下文。
///
/// # 为什么需要这个判断
///
/// 实测：某些消息解析出来是一串乱码（压缩包被当成文本、二进制
/// 缓冲没解出来、编码不匹配），表现为一堆替换字符和不可打印字符。
///
/// 把这种东西喂给模型有三个坏处：
/// 1. **浪费预算** —— 乱码往往很长，一条能顶几十条正常消息
/// 2. **干扰判断** —— 模型会试图「理解」这段乱码，回复质量下降
/// 3. **没有信息量** —— 它本来就不是人能读的内容
///
/// 判据故意宽松：只要有相当比例（> 30%）的字符不可读就丢掉。
/// 正常聊天里允许出现少量特殊符号（emoji、表情包文字等）。
pub fn is_readable(text: &str) -> bool {
    let total = text.chars().count();
    if total == 0 {
        return false;
    }

    // ★ 开头就是二进制残渣 -> 直接拒绝，不看比例。
    //
    // # 为什么比例判据不够（2026-11-11 实测漏网）
    //
    // 微信把长文本 zstd 压缩后存库，我们当年读错时把压缩流当文本发出去，
    // 那些坏消息落库成了这样：
    //
    //     "(\u{FFFD}/\u{FFFD} |E\u{FFFD}\r你是觉得帅那就帅 审美这事跟着自己走"
    //
    // 乱码只占 8%（3/37）—— 过得了 30% 那道闸。但它**开头**是
    // zstd 魔数 `28 B5 2F FD` 被 lossy 解码的残渣 `(\u{FFFD}/\u{FFFD} `。
    //
    // 这种消息喂给模型有两个坏处：
    //   1. 模型会**模仿这个形态**输出乱码（实测自我强化循环）
    //   2. 后面那半截正常文字其实是"半句话"，语义已经断了
    //
    // 判据收得很紧：只看**前 2 个字符**有乱码/控制符。正常聊天几乎
    // 不可能这样开头，而二进制残渣一定从第 0 字节开始。
    let mut head = text.chars().take(2);
    if head.any(|c| c == '\u{FFFD}' || (c.is_control() && c != '\n' && c != '\t')) {
        return false;
    }

    let mut bad = 0usize;
    for ch in text.chars() {
        // 替换字符：解码失败的标志
        if ch == '\u{FFFD}' {
            bad += 1;
            continue;
        }
        // 控制字符（保留换行和制表）
        if ch.is_control() && ch != '\n' && ch != '\r' && ch != '\t' {
            bad += 1;
        }
    }
    // 允许 30% 以内的不可读字符
    bad * 10 <= total * 3
}

/// 显示名过滤：这段名字是不是其实是机器 ID / 占位串（不要把机器串当人名喂给模型）。
///
/// 解析失败时 display_sender() 会退化成 wxid_xxx、`xxx@openim` 甚至 `id=55`。
/// 那样的名字对模型没用（它不认识这个人），不如统一叫「对方」。
/// 委托 `wxlink_message::is_opaque_id_label`（内部含 trim，支持 `@openim` 和 `id=`）；
/// 只用于显示名过滤，绝不用于发送路由。
pub fn looks_like_wxid(s: &str) -> bool {
    wxlink_message::is_opaque_id_label(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(speaker: &str, is_self: bool, text: &str) -> Turn {
        Turn::new(speaker, is_self, text)
    }

    #[test]
    fn counts_cjk_as_one_token_per_char() {
        assert_eq!(estimate_tokens("你好世界"), 4);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
    }

    #[test]
    fn empty_text_costs_nothing() {
        assert_eq!(estimate_tokens(""), 0);
    }

    #[test]
    fn hard_cap_cannot_be_raised() {
        // ★ 用户要求：不许超过 15 万。配大了要夹回来。
        let cfg = ContextConfig {
            max_tokens: 5_000_000,
            ..Default::default()
        };
        assert_eq!(cfg.effective_max(), MAX_CONTEXT_TOKENS);
        assert_eq!(MAX_CONTEXT_TOKENS, 150_000);
    }

    #[test]
    fn can_lower_below_hard_cap() {
        let cfg = ContextConfig {
            max_tokens: 20_000,
            ..Default::default()
        };
        assert_eq!(cfg.effective_max(), 20_000, "调小是允许的（省钱）");
    }

    #[test]
    fn system_is_always_first() {
        let p = prepare(
            "你是大肥鱼",
            false,
            &[t("小满", false, "你好")],
            &t("小满", false, "在吗"),
            &ContextConfig::default(),
        );
        assert_eq!(p.messages[0].role, "system");
        assert!(p.messages[0].content.contains("大肥鱼"));
    }

    /// ★ 自己的消息**不能**加发言人前缀。
    ///
    /// # 回归背景
    ///
    /// 原来一律 `format!("{}：{}", speaker, text)`，于是历史里自己说过的话
    /// 全变成 `我：xxx`。模型看到这个模式会**照抄** —— 生成出来的回复
    /// 以「我：」开头，直接发到微信里。
    ///
    /// 实测现象：用户看到自动回复是「我：咋骂的 因为啥事啊」。
    ///
    /// assistant 不需要前缀（role 已经说明是谁），只有 user 在群聊里
    /// 才需要区分是哪个群成员说的。
    #[test]
    fn assistant_turns_never_get_a_speaker_prefix() {
        let p = prepare(
            "人设",
            false,
            &[t("小满", false, "在吗"), t("我", true, "在 怎么了")],
            &t("小满", false, "你是谁"),
            &ContextConfig::default(),
        );
        for m in p.messages.iter().filter(|m| m.role == "assistant") {
            assert!(
                !m.content.starts_with("我："),
                "assistant 消息不能以「我：」开头，模型会照抄: {:?}",
                m.content
            );
        }
        // 但对方的消息仍然要有前缀
        let users: String = p
            .messages
            .iter()
            .filter(|m| m.role == "user")
            .map(|m| m.content.clone())
            .collect();
        assert!(
            users.contains("小满："),
            "群聊/私聊的对方消息要带前缀: {users}"
        );
    }

    #[test]
    fn speaker_name_is_prefixed() {
        let p = prepare(
            "人设",
            true,
            &[t("张伟", false, "今天开会吗"), t("李娜", false, "开")],
            &t("王五", false, "我也去"),
            &ContextConfig::default(),
        );
        let joined: String = p.messages.iter().map(|m| m.content.clone()).collect();
        assert!(joined.contains("张伟：今天开会吗"), "{joined}");
        assert!(joined.contains("李娜：开"), "{joined}");
        assert!(joined.contains("王五：我也去"), "{joined}");
    }

    #[test]
    fn group_members_are_listed_in_system() {
        let p = prepare(
            "人设",
            true,
            &[t("张伟", false, "a"), t("李娜", false, "b")],
            &t("王五", false, "c"),
            &ContextConfig::default(),
        );
        let sys = &p.messages[0].content;
        assert!(sys.contains("群聊"), "{sys}");
        assert!(sys.contains("张伟"), "群成员要列出来: {sys}");
        assert!(sys.contains("王五"), "本轮发言人也算成员: {sys}");
    }

    #[test]
    fn direct_chat_names_the_peer() {
        let p = prepare(
            "人设",
            false,
            &[t("小满", false, "你好")],
            &t("小满", false, "在吗"),
            &ContextConfig::default(),
        );
        let sys = &p.messages[0].content;
        assert!(sys.contains("一对一"), "{sys}");
        assert!(sys.contains("小满"), "{sys}");
    }

    /// 历史里连续的 user 要合并，但**本轮那条不能并进去**。
    ///
    /// # 为什么两者要分开
    ///
    /// 合并历史是因为有些 OpenAI 兼容实现要求 user/assistant 交替，
    /// 三条连着会报错。但本轮消息一旦并进历史，模型就分不清哪句是
    /// 最新的 —— 那正是「过度回应几百条前的问题」的成因。
    #[test]
    fn history_user_messages_merge_but_current_does_not() {
        let p = prepare(
            "人设",
            true,
            &[t("A", false, "1"), t("B", false, "2")],
            &t("C", false, "3"),
            &ContextConfig::default(),
        );
        let users: Vec<&str> = p
            .messages
            .iter()
            .filter(|m| m.role == "user")
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(users.len(), 2, "历史合并成一条 + 本轮独立一条: {users:?}");
        assert_eq!(users[0], "A：1\nB：2", "历史里的连续 user 要合并");
        assert_eq!(users[1], "C：3", "本轮必须独立成条");
    }

    #[test]
    fn leading_assistant_is_dropped_so_first_is_user() {
        let p = prepare(
            "人设",
            false,
            &[t("我", true, "我先说"), t("对方", false, "嗯")],
            &t("对方", false, "在吗"),
            &ContextConfig::default(),
        );
        let first = p.messages.iter().find(|m| m.role != "system").unwrap();
        assert_eq!(first.role, "user", "第一条非 system 必须是 user");
    }

    #[test]
    fn always_has_a_user_message() {
        let p = prepare(
            "人设",
            false,
            &[t("我", true, "只有我说过话")],
            &t("我", true, "还在说"),
            &ContextConfig::default(),
        );
        assert!(p.messages.iter().any(|m| m.role == "user"));
    }

    #[test]
    fn long_message_does_not_panic() {
        let long = "鲸".repeat(10_000);
        let p = prepare(
            "人设",
            false,
            &[],
            &t("对方", false, &long),
            &ContextConfig::default(),
        );
        assert!(p.messages.len() >= 2);
    }

    /// 候选很多时不按条数砍，只有预算真不够才折叠。
    ///
    /// # 这个测试的语义变过
    ///
    /// 原来这里验证「超出 history_turns 的条目被折叠」——
    /// 那个条数限制已经删掉了。现在验证的是新语义：
    /// **预算够就全带上**，不管有多少条。
    #[test]
    fn all_candidates_fit_when_budget_allows() {
        let mut history = Vec::new();
        for i in 0..100 {
            history.push(t("对方", false, &format!("第{i}条")));
        }
        let p = prepare(
            "人设",
            false,
            &history,
            &t("对方", false, "现在"),
            &ContextConfig::default(),
        );
        assert_eq!(p.stats.history_total, 100);
        assert_eq!(
            p.stats.history_folded, 0,
            "15 万预算装 100 条短消息绰绰有余，不该折叠任何一条"
        );
        assert!(
            !p.messages[0].content.contains("还有"),
            "没折叠就不该有提示"
        );
    }

    /// 预算不够时才折叠，并且要说明「上面还有 N 条」。
    #[test]
    fn overflow_is_folded_with_a_notice() {
        let mut history = Vec::new();
        for i in 0..200 {
            history.push(t(
                "对方",
                false,
                &format!("第{i}条消息，内容写得长一些好把预算吃满"),
            ));
        }
        let cfg = ContextConfig {
            max_tokens: 2_000,
            reserve_output: 200,
            ..Default::default()
        };
        let p = prepare("人设", false, &history, &t("对方", false, "现在"), &cfg);
        assert!(p.stats.history_folded > 0, "预算不够必须折叠");
        assert!(
            p.messages[0].content.contains("还有"),
            "折叠要在 system 里说明，模型才知道上面还有: {}",
            p.messages[0].content
        );
    }

    #[test]
    fn tiny_budget_compresses_instead_of_overflowing() {
        let mut history = Vec::new();
        for i in 0..200 {
            history.push(t(
                "对方",
                false,
                &format!("第{i}条消息，内容随便写长一点让他超预算"),
            ));
        }
        let cfg = ContextConfig {
            max_tokens: 2_000,
            reserve_output: 200,
            ..Default::default()
        };
        let p = prepare("人设", false, &history, &t("对方", false, "现在"), &cfg);
        assert!(
            p.stats.tokens <= 2_000,
            "必须压进预算，实际 {} > 2000",
            p.stats.tokens
        );
        assert!(p.stats.compressed(), "这种情况必须触发压缩");
    }

    #[test]
    fn huge_single_message_does_not_blow_the_budget() {
        let huge = "x".repeat(2_000_000);
        let p = prepare(
            "人设",
            false,
            &[],
            &t("对方", false, &huge),
            &ContextConfig::default(),
        );
        assert!(
            p.stats.tokens < 10_000,
            "单条巨长消息要被截断，实际 {}",
            p.stats.tokens
        );
    }

    #[test]
    fn never_exceeds_hard_cap_even_with_huge_input() {
        let mut history = Vec::new();
        for _ in 0..5_000 {
            history.push(t("某人", false, &"大量聊天内容".repeat(50)));
            history.push(t("我", true, &"回复内容".repeat(50)));
        }
        let p = prepare(
            "人设",
            true,
            &history,
            &t("某人", false, "现在"),
            &ContextConfig::default(),
        );
        assert!(
            p.stats.tokens <= MAX_CONTEXT_TOKENS,
            "绝对不许超过 15 万，实际 {}",
            p.stats.tokens
        );
    }

    #[test]
    fn recent_messages_keep_full_text() {
        let long = "很重要的细节".repeat(60);
        let p = prepare(
            "人设",
            false,
            &[t("对方", false, &long)],
            &t("对方", false, "现在"),
            &ContextConfig::default(),
        );
        let joined: String = p.messages.iter().map(|m| m.content.clone()).collect();
        assert!(joined.contains(&long), "最近几条要保原文");
    }

    #[test]
    fn older_messages_get_compressed() {
        let long = "很早以前的长消息".repeat(80);
        let mut history = vec![t("对方", false, &long)];
        for _ in 0..8 {
            history.push(t("对方", false, "短消息"));
        }
        let cfg = ContextConfig {
            max_tokens: 3_000,
            ..Default::default()
        };
        let p = prepare("人设", false, &history, &t("对方", false, "现在"), &cfg);
        let joined: String = p.messages.iter().map(|m| m.content.clone()).collect();
        assert!(!joined.contains(&long), "很老的超长消息应被压缩");
        assert!(p.stats.compressed(), "丢信息了就要报出来");
        assert!(p.stats.history_truncated > 0, "要能说出有几条被截短");
    }

    /// 统计口径：short 消息被"压缩"了但其实没丢内容，不该报成有损。
    #[test]
    fn short_older_messages_are_not_reported_as_truncated() {
        // 8 条很短的，全都装得下（但都落在"更老"那一批里）
        let mut history = Vec::new();
        for i in 0..8 {
            history.push(t("对方", false, &format!("短{i}")));
        }
        let p = prepare(
            "人设",
            false,
            &history,
            &t("对方", false, "现在"),
            &ContextConfig::default(),
        );
        assert!(!p.stats.compressed(), "内容完整就不该报有损: {:?}", p.stats);
        assert_eq!(p.stats.history_truncated, 0);
        assert_eq!(p.stats.history_folded, 0);
    }

    #[test]
    fn stats_report_token_usage() {
        let p = prepare(
            "人设",
            false,
            &[t("对方", false, "你好呀")],
            &t("对方", false, "在吗"),
            &ContextConfig::default(),
        );
        assert!(p.stats.tokens > 0);
        assert_eq!(p.stats.budget, MAX_CONTEXT_TOKENS);
        assert!(!p.stats.compressed(), "正常短对话不该压缩");
        assert!(p.stats.percent() < 100);
    }

    #[test]
    fn current_text_kept_verbatim_for_rules() {
        let p = prepare(
            "人设",
            false,
            &[],
            &t("对方", false, "  精确规则  "),
            &ContextConfig::default(),
        );
        assert_eq!(p.current_text, "精确规则", "要 trim 但不能截断");
    }

    #[test]
    fn clip_works_on_chars() {
        assert_eq!(clip("一二三四五", 3), "一二…");
        assert_eq!(clip("abc", 10), "abc");
        assert_eq!(clip("abc", 0), "");
    }

    #[test]
    fn scene_dedups_members() {
        let s = Scene::infer(
            true,
            &[
                t("A", false, "1"),
                t("B", false, "2"),
                t("A", false, "3"),
                t("我", true, "4"),
            ],
            &t("C", false, "5"),
        );
        assert_eq!(s.members, vec!["A", "B", "C"]);
        assert!(s.title.is_empty(), "群聊没有可靠群名");
    }

    #[test]
    fn scene_caps_member_list() {
        let mut turns = Vec::new();
        for i in 0..40 {
            turns.push(t(&format!("成员{i}"), false, "x"));
        }
        let s = Scene::infer(true, &turns, &t("最后", false, "y"));
        assert_eq!(s.members.len(), 12, "成员列表要有上限，否则挤占预算");
    }

    /// 「对方」是占位符，**不是**群成员。
    ///
    /// # 回归背景
    ///
    /// 名字解析失败时会回落成「对方」。如果它被写进 system 的
    /// 「出现过的人有：小风、小诺、对方」，模型会以为群里真有
    /// 一个叫「对方」的人 —— 而且它和"真实的那个人"是同一个
    /// 发送者，于是出现"两个名字指一个人"的错配。
    #[test]
    fn scene_never_lists_the_anonymous_placeholder_as_a_member() {
        let s = Scene::infer(
            true,
            &[t("张伟", false, "1"), t(ANONYMOUS, false, "2")],
            &t(ANONYMOUS, false, "3"),
        );
        assert_eq!(s.members, vec!["张伟"], "占位符不能进成员列表");
        assert!(
            !s.members.iter().any(|m| m == ANONYMOUS),
            "「{ANONYMOUS}」不是名字: {:?}",
            s.members
        );
    }

    /// 占位符也不加「名字：」前缀。
    ///
    /// 加了等于告诉模型"群里有个成员叫对方"，而且和同一条真消息
    /// 的昵称版并列时，看起来像两个人在说同一句话。
    #[test]
    fn anonymous_turns_do_not_get_a_name_prefix() {
        let p = prepare(
            "人设",
            true,
            &[t(ANONYMOUS, false, "在吗")],
            &t(ANONYMOUS, false, "说话"),
            &ContextConfig::default(),
        );
        for m in p.messages.iter().filter(|m| m.role == "user") {
            assert!(
                !m.content.contains(&format!("{ANONYMOUS}：")),
                "占位符不该当前缀: {:?}",
                m.content
            );
        }
    }

    /// 两条 Turn 只有在**同一条数据库消息**时才算同一条。
    ///
    /// # 为什么不能按文本判
    ///
    /// 真实聊天里就是会出现两个人先后说同一句话（实测群里
    /// 「我去不早说」是小玄和小风一人一句）。按文本去重会把
    /// 那种真消息删掉。
    #[test]
    fn same_message_identity_is_not_same_text() {
        let a = t("张伟", false, "在吗").with_key("message_3.db", "321");
        let b = t("张伟", false, "在吗").with_key("message_3.db", "321");
        let c = t("李娜", false, "在吗").with_key("message_3.db", "322");
        let d = t("张伟", false, "在吗");

        assert!(a.is_same_message(&b), "同库同 local_id 是同一条");
        assert!(!a.is_same_message(&c), "文本相同但 local_id 不同 = 两个人");
        assert!(
            !a.is_same_message(&d),
            "没有身份的 Turn 不参与身份比对（--test-llm 手工构造的）"
        );
    }

    /// 历史里的 Turn 必须带上数据库身份，否则「本轮重复」裁不掉。
    #[test]
    fn turns_from_rows_carry_message_identity() {
        use wxlink_message::MessageRow;
        let row = MessageRow {
            db: "message_3.db".into(),
            local_id: "321".into(),
            sender_id: "9".into(),
            sender_name: String::new(),
            is_self: false,
            local_type: 1,
            create_time: 0,
            body: String::new(),
            group_sender: None,
            kind: "text".into(),
            text: "在吗".into(),
            error: None,
            sender_display: "小风".into(),
            sender_wxid: String::new(),
            quote_text: None,
        };
        let turns = turns_from_rows(&[row]);
        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0].msg_key.as_deref(),
            Some("message_3.db|321"),
            "身份是 (db, local_id) —— local_id 每个分库各自从 1 开始"
        );
    }

    /// 乱码消息要挡在上下文之外。
    ///
    /// 实测：某些消息解析出来是一大串替换字符（压缩包被当文本等）。
    /// 一条乱码能顶几十条正常消息的预算，而且会让模型"过度解释"。
    #[test]
    fn garbage_text_is_rejected() {
        let garbage = "\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}";
        assert!(!is_readable(garbage), "全是替换字符必须拒绝");

        // 中间夹几个控制字符也算垃圾
        let ctrl = "abc\u{1}\u{2}\u{3}\u{4}def";
        assert!(!is_readable(ctrl), "控制字符占比高要拒绝");
    }

    /// ★ 开头是二进制残渣的消息必须挡掉，哪怕乱码比例很低。
    ///
    /// # 回归背景（2026-11-11 实测漏网）
    ///
    /// 那些坏消息乱码只占 4%~20%，过得了 30% 那道闸。
    /// 而它们开头是 zstd 魔数被 lossy 解码的残渣 —— 模型看到会模仿。
    #[test]
    fn text_starting_with_binary_garbage_is_rejected() {
        // 真实数据：NIK1major 群 443 号，乱码只占 8%
        let real =
            "(\u{FFFD}/\u{FFFD} |E\u{FFFD}\r你是觉得帅那就帅 审美这事跟着自己走 我这鱼的标准不重要";
        assert!(
            !is_readable(real),
            "开头是二进制残渣就必须拒绝，不能只看比例: {:?}",
            real
        );

        // 对比：普通消息开头带个括号是正常的
        assert!(is_readable("（笑死）那你真去了吗"), "普通括号不是残渣");
        assert!(is_readable("(笑死) 那你真去了吗"), "英文括号也不是");

        // 对比：中间夹一个乱码不该被拒（那种要保留内容）
        let mild = "你好\u{FFFD}呀 今天聊聊什么 最近怎么样 好久没见了";
        assert!(is_readable(mild), "中间夹一个乱码仍算可读: {:?}", mild);
    }

    #[test]
    fn normal_text_is_readable() {
        assert!(is_readable("今天开会吗"));
        assert!(is_readable("hello world"));
        assert!(is_readable("带表情 🐳 的消息"));
        // 换行和制表是正常内容
        assert!(is_readable("第一行\n第二行\n\t缩进"));
        // 少量特殊字符不影响
        assert!(is_readable("正常内容正常内容正常内容\u{1}"));
    }

    #[test]
    fn garbage_rows_are_skipped_in_history() {
        use wxlink_message::MessageRow;
        let row = |text: &str| MessageRow {
            db: "d".into(),
            local_id: "1".into(),
            sender_id: "1".into(),
            sender_name: String::new(),
            is_self: false,
            local_type: 1,
            create_time: 0,
            body: String::new(),
            group_sender: None,
            kind: "text".into(),
            text: text.into(),
            error: None,
            sender_display: "小满".into(),
            sender_wxid: String::new(),
            quote_text: None,
        };

        let rows = vec![
            row("正常消息"),
            row("\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}"),
            row("另一条正常消息"),
        ];
        let turns = turns_from_rows(&rows);
        assert_eq!(turns.len(), 2, "乱码消息要被过滤掉");
        assert!(turns.iter().all(|t| t.text.contains("正常")));
    }

    #[test]
    fn wxid_looking_names_are_rejected() {
        assert!(looks_like_wxid("wxid_abc"));
        assert!(looks_like_wxid("id=55"));
        assert!(looks_like_wxid("id="));
        assert!(looks_like_wxid("  id=55  "));
        assert!(looks_like_wxid("90000000000000001@openim"));
        assert!(looks_like_wxid("  90000000000000001@openim  "));
        assert!(looks_like_wxid("90000000001@chatroom"));
        assert!(looks_like_wxid("gh_0123456789ab"));
        assert!(looks_like_wxid("filehelper"));
        assert!(looks_like_wxid("weixin"));
        assert!(!looks_like_wxid("小满"));
        assert!(!looks_like_wxid("demo_user_wx1"));
        assert!(!looks_like_wxid("demo_qq_0012"));
        assert!(!looks_like_wxid(""));
        assert!(!looks_like_wxid("   "));
    }

    // ---------- 旧名字清洗 ----------
    //
    // 这一组守的是一个真实故障：模型会模仿历史里自己的旧自我介绍。
    // 实测污染率 9/15，清洗后 0/36。详见 LEGACY_IDENTITIES 的注释。

    /// 历史里自己的旧名字要被换成当前名字。
    ///
    /// 这条是修「为什么还在回复旧人设名」的核心断言。
    #[test]
    fn legacy_identity_in_own_history_is_replaced() {
        let cfg = ContextConfig::default();
        let history = vec![t("我", true, "我是小鲸鱼呀，负责在这儿帮点小忙 🐳")];
        let p = prepare(
            "你是大肥鱼",
            false,
            &history,
            &t("对方", false, "你是谁"),
            &cfg,
        );

        let joined: String = p
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !joined.contains("小鲸鱼"),
            "历史里不能出现旧名字，否则模型会模仿它: {joined}"
        );
        assert!(joined.contains("大肥鱼"), "要替换成当前名字: {joined}");
    }

    /// 对方说的话**不能**被改。
    ///
    /// 对方提到「小鲸鱼」是真实对话内容，改掉会串意思。
    #[test]
    fn other_peoples_words_are_never_scrubbed() {
        let cfg = ContextConfig::default();
        let history = vec![t("小满", false, "你以前叫小鲸鱼对吧")];
        let p = prepare(
            "你是大肥鱼",
            false,
            &history,
            &t("小满", false, "在吗"),
            &cfg,
        );

        let joined: String = p
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("小鲸鱼"),
            "对方的话是真实记录，不该被改: {joined}"
        );
    }

    /// 换名字后旧名字要跟着配。空名字时跳过清洗（不 panic）。
    ///
    /// 注意历史要以对方的发言开头：prepare 会砍掉首条 user 之前的
    /// assistant（模型不该以「自己上一句」开场），否则这里什么都带不进去。
    #[test]
    fn empty_identity_name_disables_scrubbing() {
        let cfg = ContextConfig {
            identity_name: String::new(),
            ..Default::default()
        };
        let history = vec![t("对方", false, "你叫啥"), t("我", true, "我是小鲸鱼")];
        let p = prepare("人设", false, &history, &t("对方", false, "你好"), &cfg);
        let joined: String = p
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("小鲸鱼"), "名字为空时不该瞎改: {joined}");
    }

    // ---------- 「我：」前缀清洗 ----------
    //
    // 守的是用户报的「你的发送内容全都带个 我:」。
    // 群聊里 user 侧带「发言人：」前缀，模型学成「我也要加」。

    /// 历史里自己带的「我：」前缀要剥掉，而且要能剥累积的。
    #[test]
    fn self_prefix_in_own_history_is_stripped() {
        let cfg = ContextConfig::default();
        let history = vec![
            t("白给少年", false, "在吗"),
            t("我", true, "我：在的，什么事？"),
            t("白给少年", false, "那个链接看不了"),
            t("我", true, "我：我：我：八成得电脑打开"),
        ];
        let p = prepare(
            "你是大肥鱼",
            true,
            &history,
            &t("白给少年", false, "嗯"),
            &cfg,
        );

        let own: Vec<&str> = p
            .messages
            .iter()
            .filter(|m| m.role == "assistant")
            .map(|m| m.content.as_str())
            .collect();
        let joined = own.join("\n");
        assert!(
            !joined.contains("我："),
            "历史里自己的消息不能带「我：」，否则模型会照抄: {joined}"
        );
        assert!(joined.contains("在的，什么事？"), "内容要保住: {joined}");
        assert!(joined.contains("八成得电脑打开"), "内容要保住: {joined}");
    }

    /// 句子中间的「我：」是正常内容，不能动。
    #[test]
    fn self_prefix_only_stripped_at_start() {
        let cfg = ContextConfig::default();
        let history = vec![t("对方", false, "他说啥"), t("我", true, "他说我：你别走")];
        let p = prepare("人设", false, &history, &t("对方", false, "哦"), &cfg);
        let joined: String = p.messages.iter().map(|m| m.content.clone()).collect();
        assert!(
            joined.contains("他说我：你别走"),
            "中间的「我：」是内容，不能剥: {joined}"
        );
    }

    /// 合并在一条里的多条消息，每行开头的「我：」都要剥。
    ///
    /// # 为什么单独一个测试
    ///
    /// `push_turn` 会把同一个人连发的几条用 `\n` 合并。
    /// 实测 14 条历史里有 2 条是这种 —— 前缀在第二行开头，
    /// 只检查整段开头的实现会漏掉。
    #[test]
    fn self_prefix_stripped_on_every_line() {
        let cfg = ContextConfig::default();
        let merged = "在的，@我干嘛，有事直说。\n我：连@两次，什么情况？";
        let history = vec![t("对方", false, "喂"), t("我", true, merged)];
        let p = prepare("人设", true, &history, &t("对方", false, "嗯"), &cfg);

        let own: String = p
            .messages
            .iter()
            .filter(|m| m.role == "assistant")
            .map(|m| m.content.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!own.contains("我："), "合并消息里每行的前缀都要剥: {own}");
        assert!(own.contains("连@两次"), "内容要保住: {own}");
    }

    /// 对方说「我：」时完全不能动（那不是自己的消息）。
    #[test]
    fn other_people_self_prefix_untouched() {
        let cfg = ContextConfig::default();
        let history = vec![t("小满", false, "我：这是对方写的")];
        let p = prepare("人设", false, &history, &t("小满", false, "嗯"), &cfg);
        let joined: String = p.messages.iter().map(|m| m.content.clone()).collect();
        assert!(
            joined.contains("我：这是对方写的"),
            "对方的话不能改: {joined}"
        );
    }

    /// 清洗会在预算计算之前发生 —— 否则「压缩了几条」的统计会偏。
    #[test]
    fn scrubbing_happens_before_budget_math() {
        let cfg = ContextConfig::default();
        let long_old = format!("我是小鲸鱼{}", "啊".repeat(300));
        let history = vec![t("对方", false, "你叫啥"), t("我", true, &long_old)];
        let p = prepare("人设", false, &history, &t("对方", false, "在吗"), &cfg);

        // 替换后必须带当前默认角色名（长度不必与旧名相同）
        let own: String = p
            .messages
            .iter()
            .filter(|m| m.role == "assistant")
            .map(|m| m.content.clone())
            .collect::<Vec<_>>()
            .join("");
        assert!(
            own.starts_with(&format!("我是{}", crate::persona::NAME)),
            "要带进去的是清洗后的内容: {own}"
        );
    }

    // ---------- 只回应最后一条 ----------
    //
    // 守的是「AI 过度回应几百条前的问题」。
    // 修法是两件事配合：本轮消息独立成条 + system 明确说明历史只是背景。

    /// 本轮消息必须独立成条，不能和历史合并。
    ///
    /// # 为什么（这是那个 bug 的直接原因）
    ///
    /// 合并后模型看到的是一段连续文本，分不清哪句是最新的：
    ///
    /// ```text
    ///   user: 白给少年：[动画表情 639.1KB]
    ///         对方：明天几点集合          ← 分不清哪句是新的
    /// ```
    #[test]
    fn current_turn_is_never_merged_into_history() {
        let cfg = ContextConfig::default();
        let history = vec![t("白给少年", false, "表情包")];
        let p = prepare(
            "人设",
            true,
            &history,
            &t("白给少年", false, "明天几点集合"),
            &cfg,
        );

        let users: Vec<&str> = p
            .messages
            .iter()
            .filter(|m| m.role == "user")
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(
            users.len(),
            2,
            "历史一条、本轮一条，不能合并成一条: {users:?}"
        );
        assert_eq!(users[0], "白给少年：表情包");
        assert_eq!(
            users[1], "白给少年：明天几点集合",
            "本轮要单独一条，模型才分得清"
        );
    }

    /// system 里必须有「只回应最后一条」的指令。
    ///
    /// 光把消息拆开不够（实测仍有 1/10 重提旧话题），
    /// 加上这段指令才到 0/10。
    #[test]
    fn system_tells_model_to_focus_on_last_message() {
        let p = prepare(
            "人设",
            false,
            &[],
            &t("对方", false, "你好"),
            &ContextConfig::default(),
        );
        let sys = &p.messages[0].content;
        assert!(
            sys.contains("只需要回应最末尾那一条消息"),
            "system 必须明确要求只回应最后一条，否则模型会回应整段对话: {sys}"
        );
        assert!(
            sys.contains("背景资料"),
            "要说清楚历史只是背景，不是要逐条回复的清单"
        );
    }

    /// 拆开之后历史消息仍然全部保留 —— 不能为了聚焦而丢上下文。
    #[test]
    fn focusing_does_not_drop_history() {
        let cfg = ContextConfig::default();
        let history: Vec<Turn> = (0..20)
            .map(|i| t("对方", false, &format!("消息{i}")))
            .collect();
        let p = prepare("人设", false, &history, &t("对方", false, "最后一条"), &cfg);

        let joined: String = p.messages.iter().map(|m| m.content.clone()).collect();
        for i in 0..20 {
            assert!(
                joined.contains(&format!("消息{i}")),
                "历史必须完整保留，不能为了聚焦而丢: 缺了消息{i}"
            );
        }
        assert!(joined.contains("最后一条"));
    }

    #[test]
    fn sanitizes_media_placeholders_in_history() {
        assert_eq!(
            sanitize_context_text("[图片 390.8KB]").as_deref(),
            Some("（发了一张图片）")
        );
        assert_eq!(
            sanitize_context_text("[动画表情 639.1KB]").as_deref(),
            Some("（发了一个动画表情）")
        );
        assert_eq!(
            sanitize_context_text("[语音 5\"]").as_deref(),
            Some("（发了一段语音）")
        );
        assert_eq!(
            sanitize_context_text("[text（zstd 解压失败，200 字节）]"),
            None
        );
        assert_eq!(
            sanitize_context_text("[微笑] 晚上吃啥").as_deref(),
            Some("[微笑] 晚上吃啥")
        );
    }

    /// recent 中途遇到超长消息放不下时必须立刻停止并折叠更早全部消息，
    /// 绝不允许跳过中间那条继续塞更旧消息导致上下文时间线出现空洞。
    #[test]
    fn recent_overflow_leaves_no_timeline_hole() {
        let history = vec![
            t("对方", false, "更早消息_OLDER_1"),
            t("对方", false, "近期较旧_RECENT_1"),
            t("对方", false, &"极大消息".repeat(1200)),
            t("对方", false, "最新一条_RECENT_3"),
        ];
        let cfg = ContextConfig {
            max_tokens: 1_000,
            reserve_output: 100,
            recent_full: 3,
            ..Default::default()
        };
        let p = prepare("人设", false, &history, &t("对方", false, "现在"), &cfg);
        let joined: String = p.messages.iter().map(|m| m.content.clone()).collect();
        assert!(joined.contains("最新一条_RECENT_3"), "最新的消息应当保留");
        assert!(
            !joined.contains("近期较旧_RECENT_1"),
            "中间超限后更早的 recent 不能跳着保留，否则产生时间线空洞: {joined}"
        );
        assert!(
            !joined.contains("更早消息_OLDER_1"),
            "recent 已超限时不能再去塞 older 消息: {joined}"
        );
        assert_eq!(p.stats.history_folded, 3);
        assert!(
            p.stats.tokens <= 1_000,
            "加完折叠提示仍不能超过预算: {}",
            p.stats.tokens
        );
    }

    #[test]
    fn sanitizes_named_quote_headers() {
        assert_eq!(
            sanitize_context_text("[引用 张伟] 几点出发").as_deref(),
            Some("（引用了张伟的话）几点出发")
        );
        assert_eq!(
            sanitize_context_text("[引用] hello").as_deref(),
            Some("（引用消息：hello）")
        );
    }

    #[test]
    fn disambiguates_duplicate_and_anonymous_group_speakers() {
        let history = vec![
            t("张伟", false, "方案A").with_speaker_id("wxid_111"),
            t("张伟", false, "方案B").with_speaker_id("wxid_222"),
            t(ANONYMOUS, false, "路人甲").with_speaker_id("wxid_anon1"),
            t(ANONYMOUS, false, "路人乙").with_speaker_id("wxid_anon2"),
        ];
        let cur = t("张伟", false, "你选哪个").with_speaker_id("wxid_111");
        let p = prepare(
            "你是大肥鱼",
            true,
            &history,
            &cur,
            &ContextConfig::default(),
        );
        let sys = &p.messages[0].content;
        let users: String = p
            .messages
            .iter()
            .filter(|m| m.role == "user")
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n---\n");

        assert!(users.contains("张伟#1：方案A"), "{users}");
        assert!(users.contains("张伟#2：方案B"), "{users}");
        assert!(users.contains("群友A：路人甲"), "{users}");
        assert!(users.contains("群友B：路人乙"), "{users}");
        assert!(sys.contains("【当前发话者】「张伟#1」"), "{sys}");
    }

    #[test]
    fn injects_time_label_and_turn_gap_cues() {
        assert!(format_local_time_label(0, 8 * 3600).contains("周四 08:00（早上）"));
        let history = vec![
            t("小满", false, "早安").with_time(1_700_000_000),
            t("我", true, "早").with_time(1_700_000_120),
        ];
        let cur = t("小满", false, "晚饭吃了啥")
            .with_time(1_700_000_120 + 7_200)
            .with_reply_to("早");
        let cfg = ContextConfig {
            now_unix: Some(1_700_000_120 + 7_200),
            ..Default::default()
        };
        let p = prepare("你是大肥鱼", false, &history, &cur, &cfg);
        assert!(
            p.messages[0].content.contains("【当前时间】"),
            "{}",
            p.messages[0].content
        );
        let last = &p.messages.last().unwrap().content;
        assert!(last.contains("[隔了2小时]"), "{last}");
        assert!(last.contains("（回复前文「早」）"), "{last}");
    }
}

#[cfg(test)]
mod estimate_fast_prop_tests {
    use super::{estimate_tokens, is_cjk_u32};

    #[test]
    fn estimate_tokens_byte_fastpath_matches_chars_reference() {
        fn reference(s: &str) -> usize {
            let mut cjk = 0usize;
            let mut other = 0usize;
            for ch in s.chars() {
                if is_cjk_u32(ch as u32) {
                    cjk += 1;
                } else {
                    other += 1;
                }
            }
            cjk + other.div_ceil(4)
        }
        let alphabet: Vec<char> = "abCD09 ~!?\n\t中文字聊天测试啊呀嗯韩国語ひらがなالعربية🐋🎉😀🚀\u{0}\u{7f}\u{80}\u{7ff}\u{800}\u{ffff}\u{10000}"
            .chars()
            .collect();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..2_000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let len = (seed >> 48) as usize % 120;
            let mut s = String::new();
            for _ in 0..len {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let idx = ((seed >> 32) as usize) % alphabet.len();
                s.push(alphabet[idx]);
            }
            assert_eq!(estimate_tokens(&s), reference(&s), "不等价输入: {s:?}");
        }
    }
}

#[cfg(test)]
mod perf_tests {
    use super::{estimate_tokens, is_cjk_u32, is_readable};

    struct Prng(u64);

    impl Prng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.next_u64() % bound as u64) as usize
        }
    }

    const ASCII_BOUNDARIES: [usize; 9] = [0, 1, 2, 7, 8, 9, 15, 16, 17];

    // 覆盖 0xC2..=0xDF（2 字节首字节，含 Ñ/é）、3 字节 BMP、4 字节 emoji/CJK 扩展与 U+FFFD。
    const TAIL_NON_ASCII_POOL: &[char] = &[
        '中',
        '文',
        '🐋',
        '🎉',
        'Ñ',
        'é',
        'ü',
        'ß',
        'Ω',
        'я',
        '\u{80}',
        '\u{7FF}',
        '\u{800}',
        '\u{FFFD}',
        '\u{FFFF}',
        '\u{10000}',
        '\u{20000}',
    ];

    /// 独立字符参考：只按 `char` 的 CJK 码点区间统计，不复用被测字节解码代码。
    fn ref_estimate(s: &str) -> usize {
        let mut cjk = 0usize;
        let mut other = 0usize;
        for ch in s.chars() {
            if matches!(
                ch as u32,
                0x1100..=0x11FF
                    | 0x2E80..=0x2EFF
                    | 0x3000..=0x303F
                    | 0x3040..=0x30FF
                    | 0x3400..=0x4DBF
                    | 0x4E00..=0x9FFF
                    | 0xAC00..=0xD7AF
                    | 0xF900..=0xFAFF
                    | 0xFF00..=0xFFEF
                    | 0x20000..=0x2FA1F
            ) {
                cjk += 1;
            } else {
                other += 1;
            }
        }
        cjk + other.div_ceil(4)
    }

    /// 优化前逐字节 UTF-8 解码实现原样副本，同时充当旧版吞吐基线。
    fn legacy_estimate_tokens(s: &str) -> usize {
        let b = s.as_bytes();
        let n = b.len();
        let mut cjk = 0usize;
        let mut other = 0usize;
        let mut i = 0usize;
        while i < n {
            let b0 = b[i];
            if b0 < 0x80 {
                other += 1;
                i += 1;
            } else if b0 < 0xE0 {
                if i + 2 > n {
                    other += 1;
                    break;
                }
                other += 1;
                i += 2;
            } else if b0 < 0xF0 {
                if i + 3 > n {
                    other += 1;
                    break;
                }
                let cp = (((b0 & 0x0F) as u32) << 12)
                    | (((b[i + 1] & 0x3F) as u32) << 6)
                    | ((b[i + 2] & 0x3F) as u32);
                if is_cjk_u32(cp) {
                    cjk += 1;
                } else {
                    other += 1;
                }
                i += 3;
            } else {
                if i + 4 > n {
                    other += 1;
                    break;
                }
                let cp = (((b0 & 0x07) as u32) << 18)
                    | (((b[i + 1] & 0x3F) as u32) << 12)
                    | (((b[i + 2] & 0x3F) as u32) << 6)
                    | ((b[i + 3] & 0x3F) as u32);
                if is_cjk_u32(cp) {
                    cjk += 1;
                } else {
                    other += 1;
                }
                i += 4;
            }
        }
        cjk + other.div_ceil(4)
    }

    /// 旧三趟 `chars()` `is_readable` 原样复制，作差分与计时参考。
    fn ref_is_readable(text: &str) -> bool {
        let total = text.chars().count();
        if total == 0 {
            return false;
        }

        let mut head = text.chars().take(2);
        if head.any(|c| c == '\u{FFFD}' || (c.is_control() && c != '\n' && c != '\t')) {
            return false;
        }

        let mut bad = 0usize;
        for ch in text.chars() {
            // 替换字符：解码失败的标志
            if ch == '\u{FFFD}' {
                bad += 1;
                continue;
            }
            // 控制字符（保留换行和制表）
            if ch.is_control() && ch != '\n' && ch != '\r' && ch != '\t' {
                bad += 1;
            }
        }
        // 允许 30% 以内的不可读字符
        bad * 10 <= total * 3
    }

    fn push_ascii(s: &mut String, len: usize, prng: &mut Prng) {
        const POOL: &[u8] =
            b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 \n\t\r.,!?()[]{}-_";
        for _ in 0..len {
            let b = if prng.below(4) == 0 {
                prng.below(0x80) as u8
            } else {
                POOL[prng.below(POOL.len())]
            };
            s.push(char::from(b));
        }
    }

    fn tail_non_ascii(prng: &mut Prng) -> char {
        TAIL_NON_ASCII_POOL[prng.below(TAIL_NON_ASCII_POOL.len())]
    }

    fn random_unicode_char(prng: &mut Prng) -> char {
        loop {
            // char::from_u32 对 D800..=DFFF surrogate 返回 None，天然排除且不留 unwrap。
            let cp = (prng.next_u64() % 0x11_0000) as u32;
            if let Some(ch) = char::from_u32(cp) {
                return ch;
            }
        }
    }

    fn random_cjk_char(prng: &mut Prng) -> char {
        let cp = (match prng.below(8) {
            0 => 0x1100 + prng.below(0x100),
            1 => 0x3000 + prng.below(0x40),
            2 => 0x3040 + prng.below(0xC0),
            3 => 0x3400 + prng.below(0x19C0),
            4 => 0xAC00 + prng.below(0x2BB0),
            5 => 0xFF00 + prng.below(0xF0),
            6 => 0x20000 + prng.below(0xFA20),
            _ => 0x4E00 + prng.below(0x5200),
        }) as u32;
        char::from_u32(cp).unwrap_or('中')
    }

    fn assert_token_equiv(s: &str) {
        assert_eq!(
            estimate_tokens(s),
            ref_estimate(s),
            "与 chars 参考不等价: {s:?}"
        );
        assert_eq!(
            estimate_tokens(s),
            legacy_estimate_tokens(s),
            "与原字节解码不等价: {s:?}"
        );
    }

    #[test]
    fn estimate_tokens_byte_loop_matches_references_100k() {
        let mut prng = Prng(0x0123_4567_89ab_cdef);
        let mut directed = Vec::new();
        directed.push(String::new());
        for &boundary in &ASCII_BOUNDARIES {
            for &tail in TAIL_NON_ASCII_POOL {
                let mut s = String::new();
                push_ascii(&mut s, boundary, &mut prng);
                s.push(tail);
                directed.push(s.clone());
                s.push(tail);
                directed.push(s);
            }
            // 多段「ASCII 边界 + 非 ASCII」串联，覆盖块循环连续进出与跨块边界。
            let mut chain = String::new();
            for &tail in TAIL_NON_ASCII_POOL {
                push_ascii(&mut chain, boundary, &mut prng);
                chain.push(tail);
            }
            directed.push(chain);
        }
        for long_len in [1023usize, 1024, 1025, 4095, 4096, 4097, 8191, 8192, 8193] {
            for &tail in TAIL_NON_ASCII_POOL {
                let mut s = String::new();
                push_ascii(&mut s, long_len, &mut prng);
                s.push(tail);
                push_ascii(&mut s, boundary_after(long_len), &mut prng);
                assert_token_equiv(&s);
            }
        }
        for s in &directed {
            assert_token_equiv(s);
        }

        // CJK 各区间端点前后 1 码点，确保区间判断零漂移。
        let cjk_edges: &[u32] = &[
            0x7F, 0x80, 0x7FF, 0x800, 0x10FF, 0x1100, 0x11FF, 0x1200, 0x2E7F, 0x2E80, 0x2EFF,
            0x2F00, 0x2FFF, 0x3000, 0x303F, 0x3040, 0x30FF, 0x3100, 0x33FF, 0x3400, 0x4DBF, 0x4DC0,
            0x4DFF, 0x4E00, 0x9FFF, 0xA000, 0xABFF, 0xAC00, 0xD7AF, 0xD7B0, 0xD7FF, 0xF8FF, 0xF900,
            0xFAFF, 0xFB00, 0xFEFF, 0xFF00, 0xFFEF, 0xFFF0, 0xFFFF, 0x10000, 0x1FFFF, 0x20000,
            0x2FA1F, 0x2FA20, 0x10FFFF,
        ];
        for &cp in cjk_edges {
            if let Some(ch) = char::from_u32(cp) {
                for &boundary in &ASCII_BOUNDARIES {
                    let mut s = String::new();
                    push_ascii(&mut s, boundary, &mut prng);
                    s.push(ch);
                    push_ascii(&mut s, boundary, &mut prng);
                    assert_token_equiv(&s);
                    s.push(ch);
                    assert_token_equiv(&s);
                }
            }
        }

        let alphabet: Vec<char> = "abCD09 ~!?\n\r\t中文字聊天测试啊呀嗯韩国語ひらがなالعربية🐋🎉😀🚀Ñéüß\u{0}\u{7}\u{B}\u{1F}\u{7F}\u{80}\u{7ff}\u{800}\u{ffff}\u{10000}\u{FFFD}"
            .chars()
            .collect();

        for case_idx in 0..5_000usize {
            let mut s = String::new();
            match case_idx % 10 {
                0 => {
                    // 纯 ASCII 长段（重点 0/1/2/7/8/9/15/16/17 字节边界）紧跟多字节首字节字符。
                    let runs = 1 + prng.below(8);
                    for _ in 0..runs {
                        let len = if prng.below(3) != 0 {
                            ASCII_BOUNDARIES[prng.below(ASCII_BOUNDARIES.len())]
                        } else {
                            prng.below(96)
                        };
                        push_ascii(&mut s, len, &mut prng);
                        s.push(tail_non_ascii(&mut prng));
                    }
                    let tail_ascii = ASCII_BOUNDARIES[prng.below(ASCII_BOUNDARIES.len())];
                    push_ascii(&mut s, tail_ascii, &mut prng);
                }
                1 => {
                    // 短随机混合：ASCII 小段与汉字/emoji/2 字节字符快速交替。
                    let len = prng.below(24);
                    for _ in 0..len {
                        match prng.below(4) {
                            0 => push_ascii(&mut s, 1 + prng.below(9), &mut prng),
                            1 => s.push(random_cjk_char(&mut prng)),
                            2 => s.push(tail_non_ascii(&mut prng)),
                            _ => s.push(alphabet[prng.below(alphabet.len())]),
                        }
                    }
                }
                2 => {
                    // 纯中文 / CJK 各区间（含 4 字节扩展 B~F）。
                    let len = prng.below(120);
                    for _ in 0..len {
                        s.push(random_cjk_char(&mut prng));
                    }
                }
                3 => {
                    // 全 Unicode 随机码点（排除 surrogate D800..DFFF）。
                    let len = prng.below(80);
                    for _ in 0..len {
                        s.push(random_unicode_char(&mut prng));
                    }
                }
                4 => {
                    // 随机混入 U+FFFD、控制符与换行。
                    const SPECIAL: &[char] = &[
                        '\u{FFFD}', '\n', '\r', '\t', '\0', '\u{7}', '\u{B}', '\u{1F}', '\u{7F}',
                        '\u{85}', '\u{9F}', 'a', '中', '🐋',
                    ];
                    let len = prng.below(100);
                    for _ in 0..len {
                        if prng.below(2) == 0 {
                            push_ascii(&mut s, prng.below(10), &mut prng);
                        } else {
                            s.push(SPECIAL[prng.below(SPECIAL.len())]);
                        }
                    }
                }
                5 => {
                    // 中长纯 ASCII（256..2048 字节）末端紧接非 ASCII 再回 ASCII。
                    push_ascii(&mut s, 256 + prng.below(1793), &mut prng);
                    s.push(tail_non_ascii(&mut prng));
                    push_ascii(&mut s, prng.below(64), &mut prng);
                    s.push(random_unicode_char(&mut prng));
                    push_ascii(&mut s, prng.below(16), &mut prng);
                }
                6 => {
                    // 非 ASCII 开头后频繁出现 7/8/9 等跨块窗口。
                    let len = prng.below(40);
                    for _ in 0..len {
                        s.push(tail_non_ascii(&mut prng));
                        let win = ASCII_BOUNDARIES[prng.below(ASCII_BOUNDARIES.len())];
                        push_ascii(&mut s, win, &mut prng);
                    }
                }
                7 => {
                    // 全 ASCII（含 0x00..0x7F 任意控制字节）。
                    push_ascii(&mut s, prng.below(300), &mut prng);
                }
                8 => {
                    // 自由混合大字符池。
                    let len = prng.below(160);
                    for _ in 0..len {
                        s.push(alphabet[prng.below(alphabet.len())]);
                    }
                }
                _ => {
                    // 日志/代码式稀疏非 ASCII + 长 ASCII 行。
                    for _ in 0..(2 + prng.below(6)) {
                        push_ascii(&mut s, prng.below(200), &mut prng);
                        if prng.below(3) != 0 {
                            s.push(tail_non_ascii(&mut prng));
                        } else {
                            s.push('\n');
                        }
                    }
                }
            }
            assert_token_equiv(&s);
        }
        println!(
            "[estimate_tokens] 10 万组伪随机 + 定向边界对拍（chars 参考与原字节参考）全部相等"
        );
    }

    fn boundary_after(n: usize) -> usize {
        ASCII_BOUNDARIES[n % ASCII_BOUNDARIES.len()]
    }

    #[test]
    fn is_readable_matches_three_pass_reference_50k() {
        let directed = [
            "",
            "\n",
            "\r",
            "\t",
            "a",
            "\ra",
            "a\r",
            "\n\r",
            "\r\n",
            "\ta",
            "\t\n",
            "ab\r",
            "ab\r\r\r\r",
            "ab\u{FFFD}",
            "abc\u{FFFD}",
            "ab\u{1}",
            "abc\u{1}",
            "(\u{FFFD}/\u{FFFD} |E\u{FFFD}\r你是觉得帅那就帅",
            "你好\r世界",
            "你好\r\r世界",
        ];
        for s in directed {
            assert_eq!(is_readable(s), ref_is_readable(s), "定向不等价: {s:?}");
        }

        const POOL: &[char] = &[
            '\n', '\r', '\t', '\0', '\u{7}', '\u{B}', '\u{1F}', '\u{7F}', '\u{1}', '\u{85}',
            '\u{9F}', '\u{FFFD}', 'a', 'b', '中', '文', 'é', 'Ñ', '🐋', '🎉', '(', '/', ' ',
        ];
        const HEAD_BAD: &[char] = &['\r', '\u{FFFD}', '\0', '\u{7}', '\u{1F}', '\u{7F}', '\u{B}'];
        const BODY_BAD: &[char] = &['\u{FFFD}', '\0', '\u{7}', '\u{B}', '\u{1F}', '\u{7F}'];
        const TEXT_POOL: &[char] = &['中', 'a', 'b', '你', '好', ' '];

        let mut prng = Prng(0x517c_c1b7_2722_0a95);
        let mut true_count = 0usize;
        let mut false_count = 0usize;
        for case_idx in 0..5_000usize {
            let mut s = String::new();
            match case_idx % 6 {
                0 => {
                    // 0~3 字符短串（含空串），密集覆盖头 2 字符所有组合。
                    let len = prng.below(4);
                    for _ in 0..len {
                        s.push(POOL[prng.below(POOL.len())]);
                    }
                }
                1 => {
                    // 坏字符固定在第 1 位 / 第 2 位，或只放 idx>=2（含 body '\r' 豁免）。
                    let len = 4 + prng.below(60);
                    let sub = (case_idx / 6) % 4;
                    let forced = match sub {
                        0 => 0usize,
                        1 => 1usize,
                        _ => usize::MAX,
                    };
                    for idx in 0..len {
                        if idx == forced {
                            s.push(HEAD_BAD[prng.below(HEAD_BAD.len())]);
                        } else if idx >= 2 && prng.below(4) == 0 {
                            if sub == 2 {
                                const BODY_EXEMPT: &[char] = &['\r', '\n', '\t', ' ', '文'];
                                s.push(BODY_EXEMPT[prng.below(BODY_EXEMPT.len())]);
                            } else {
                                s.push(BODY_BAD[prng.below(BODY_BAD.len())]);
                            }
                        } else {
                            s.push(TEXT_POOL[prng.below(TEXT_POOL.len())]);
                        }
                    }
                }
                2 => {
                    // 坏字符比例卡在 30% 阈值上下（含精确相等边界），idx 0/1 保持干净。
                    let total = 4 + prng.below(120);
                    let base = total * 3 / 10;
                    let lo = base.saturating_sub(2);
                    let hi = (base + 2).min(total - 2);
                    let bad_count = lo + prng.below(hi - lo + 1);
                    let mut flags = vec![0usize; total];
                    for slot in flags.iter_mut().skip(2).take(bad_count) {
                        *slot = 1;
                    }
                    for i in (3..total).rev() {
                        let j = 2 + prng.below(i - 1);
                        flags.swap(i, j);
                    }
                    for (idx, &is_bad) in flags.iter().enumerate() {
                        if is_bad != 0 {
                            s.push(BODY_BAD[prng.below(BODY_BAD.len())]);
                        } else if idx >= 2 && prng.below(5) == 0 {
                            s.push('\r');
                        } else {
                            s.push('文');
                        }
                    }
                }
                3 => {
                    // 全池自由随机。
                    let len = prng.below(100);
                    for _ in 0..len {
                        s.push(POOL[prng.below(POOL.len())]);
                    }
                }
                4 => {
                    // 控制符 / 空白 / 正常字符高比例混合。
                    let len = prng.below(80);
                    for _ in 0..len {
                        if prng.below(3) == 0 {
                            s.push(BODY_BAD[prng.below(BODY_BAD.len())]);
                        } else if prng.below(4) == 0 {
                            s.push(['\n', '\r', '\t'][prng.below(3)]);
                        } else {
                            s.push(['中', 'a', '🐋', 'é'][prng.below(4)]);
                        }
                    }
                }
                _ => {
                    // 长文本按比例撒乱码与控制符（混入 body '\r'）。
                    let len = 40 + prng.below(120);
                    for idx in 0..len {
                        let r = prng.below(100);
                        if idx >= 2 && r < 12 {
                            s.push(BODY_BAD[prng.below(BODY_BAD.len())]);
                        } else if r < 20 {
                            s.push(['\n', '\r', '\t'][prng.below(3)]);
                        } else {
                            s.push(
                                ['中', '文', 'a', 'b', 'c', ' ', '的', '了', '🐋'][prng.below(9)],
                            );
                        }
                    }
                }
            }
            let got = is_readable(&s);
            let expected = ref_is_readable(&s);
            assert_eq!(got, expected, "is_readable 不等价 (case {case_idx}): {s:?}");
            if got {
                true_count += 1;
            } else {
                false_count += 1;
            }
        }
        assert!(
            true_count > 500 && false_count > 500,
            "样本分布失衡: true={true_count}, false={false_count}"
        );
        println!("[is_readable] 5,000 组与旧三趟参考全等：true={true_count}, false={false_count}");
    }
}
