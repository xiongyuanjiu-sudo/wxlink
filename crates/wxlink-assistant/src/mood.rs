//! 情绪状态机与长期记忆数据模型（项目原创实现）。
//!
//! # 原创与兼容说明
//!
//! 早期版本的情绪参数、状态渲染与提示词曾移植自未声明许可证的第三方插件；现版本的
//! 衰减/软膝阻尼公式与常数、语气映射、渲染模板、`JUDGE_SYSTEM` 评估规则全部为项目原创编写。
//! `MoodState` / `MoodBook` 的 serde 字段保持不变，用户已有的 `bot-state.json` 可以直接读取。
//!
//! # 模型结构
//!
//! 1. **总心情** `mood`：15~100 的连续标量，空闲时按时间常数向基线回归；
//! 2. **七维情绪** `dims`：开心/踏实/甜蜜/心疼/担心/难过/吃醋（各维有独立衰减半衰期）；
//! 3. **软膝阻尼**：越靠近上下边界，单位增量的实际步长越小（平滑压缩而非一刀切减半）；
//! 4. **长期记忆与昵称**：按作用域账本由 `MoodStore` 实例化持有并原子落盘，不使用进程级全局单例。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 情绪维度的键与中文标签（顺序固定，渲染和 JSON 键解析共用）。
pub const DIMS: &[(&str, &str)] = &[
    ("happy", "开心"),
    ("calm", "踏实"),
    ("sweet", "甜蜜"),
    ("heartache", "心疼"),
    ("worry", "担心"),
    ("sad", "难过"),
    ("jealous", "吃醋"),
];

/// 新会话的初始心情。
const DEFAULT_MOOD: i32 = 72;
/// 单聊总心情回归基线（略低于初始新鲜感，避免长期偏高不再变化）。
const BASELINE_MOOD: f64 = 68.0;
/// 总心情向基线回归的半衰期（分钟）：10 小时。
const MOOD_HALF_LIFE_MIN: f64 = 10.0 * 60.0;
/// 心情合法区间。
const MIN_MOOD: i32 = 15;
const MAX_MOOD: i32 = 100;
/// 软膝压缩宽度：距最近边界的余量小于该宽度时，增量按余量比例平滑衰减（最低保留 20%）。
const SOFT_KNEE_WIDTH: f64 = 16.0;

/// 各维度的独立衰减半衰期（分钟）：即时性的小情绪散得快，心疼/挂念留得久。
fn dim_half_life_min(key: &str) -> f64 {
    match key {
        "jealous" => 60.0,
        "happy" => 90.0,
        "sweet" => 120.0,
        "calm" | "sad" => 180.0,
        "heartache" | "worry" => 240.0,
        _ => 120.0,
    }
}

fn decay_age_min(last_decay_at: i64, now: i64) -> f64 {
    ((now - last_decay_at).max(0) as f64) / 60_000.0
}

/// 总心情衰减纯公式：不足一分钟保持原值，否则向基线回归。
fn decay_mood_value(mood: i32, age_min: f64) -> i32 {
    if age_min < 1.0 {
        return mood;
    }
    let remain = 2f64.powf(-age_min / MOOD_HALF_LIFE_MIN);
    (BASELINE_MOOD + (mood as f64 - BASELINE_MOOD) * remain).round() as i32
}

/// 单维衰减纯公式：不足一分钟原样保留；超过一分钟时负值先按 0 参与衰减并补齐该维度键。
fn decay_dim_value(cur: Option<i32>, key: &str, age_min: f64) -> i32 {
    if age_min < 1.0 {
        return cur.unwrap_or(0);
    }
    let v = cur.unwrap_or(0).max(0) as f64;
    let keep = 2f64.powf(-age_min / dim_half_life_min(key));
    (v * keep).round() as i32
}

/// 某个会话的情绪与长期记忆状态。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MoodState {
    /// 总心情 15~100。
    pub mood: i32,
    /// 七维情绪，每维 0~100。
    pub dims: BTreeMap<String, i32>,
    /// 上一次情绪变化的简短原因（过去式），帮助模型理解语气由头。
    pub last_reason: String,
    /// 上次更新时间（毫秒时间戳）。
    pub updated_at: i64,
    /// 上次衰减结算时间（毫秒时间戳）。
    pub last_decay_at: i64,
    /// 长期记忆条目（对方告诉过我的事实、约定、称呼）。
    pub facts: Vec<String>,
    /// 对方指定的昵称（如果知道）。
    pub nickname: String,
}

impl Default for MoodState {
    fn default() -> Self {
        let now = now_ms();
        let mut dims = BTreeMap::new();
        for (k, _) in DIMS {
            dims.insert((*k).to_string(), 0);
        }
        dims.insert("happy".into(), 15);
        dims.insert("calm".into(), 15);
        Self {
            mood: DEFAULT_MOOD,
            dims,
            last_reason: "刚上线，心情平静踏实".into(),
            updated_at: now,
            last_decay_at: now,
            facts: Vec::new(),
            nickname: String::new(),
        }
    }
}

impl MoodState {
    /// 按经过的时间把总心情向基线回归、各维情绪按各自半衰期衰减到 0。
    ///
    /// 用 `2^(-t/T)` 形式表达半衰期：经过一个半衰期剩余量严格减半，与调用频率无关。
    pub fn decay(&mut self, now: i64) {
        let age_min = decay_age_min(self.last_decay_at, now);
        if age_min < 1.0 {
            return;
        }

        self.mood = decay_mood_value(self.mood, age_min);
        for (k, _) in DIMS {
            let next = decay_dim_value(self.dims.get(*k).copied(), k, age_min);
            // 只在键缺失或数值变化时写入，避免已收敛到 0 的维度每次结算都分配 String 键覆盖。
            if self.dims.get(*k).copied() != Some(next) {
                self.dims.insert((*k).to_string(), next);
            }
        }

        self.last_decay_at = now;
    }

    /// 只读计算按 `now` 衰减后的总心情标量，不改账本也不克隆 `MoodState`。
    pub(crate) fn decayed_mood(&self, now: i64) -> i32 {
        decay_mood_value(self.mood, decay_age_min(self.last_decay_at, now))
    }

    /// 只读计算按 `now` 衰减后指定维度的值（`key` 为 `DIMS` 中的维度键，缺键回退 0 与原逻辑一致）。
    pub(crate) fn decayed_dim(&self, key: &str, now: i64) -> i32 {
        decay_dim_value(
            self.dims.get(key).copied(),
            key,
            decay_age_min(self.last_decay_at, now),
        )
    }

    /// 应用一轮对话带来的情绪变化（软膝阻尼 + 边界夹取）。
    pub fn apply(&mut self, delta: i32, dims_delta: &BTreeMap<String, i32>, reason: &str) {
        let now = now_ms();
        self.decay(now);

        let raw = delta.clamp(-8, 8) as f64;
        let cur = self.mood as f64;
        let headroom = if raw >= 0.0 {
            (MAX_MOOD as f64 - cur).max(0.0)
        } else {
            (cur - MIN_MOOD as f64).max(0.0)
        };
        let damping = (headroom / SOFT_KNEE_WIDTH).clamp(0.2, 1.0);
        let step = (raw * damping).round() as i32;
        self.mood = (self.mood + step).clamp(MIN_MOOD, MAX_MOOD);

        for (k, _) in DIMS {
            let d = dims_delta.get(*k).copied().unwrap_or(0).clamp(-12, 12);
            let next = self.dims.get(*k).copied().unwrap_or(0) + d;
            self.dims.insert((*k).to_string(), next.clamp(0, 100));
        }

        let r = reason.trim();
        if !r.is_empty() {
            self.last_reason = r.chars().take(120).collect();
        }
        self.updated_at = now;
        self.last_decay_at = now;
    }

    /// 记一条长期记忆（去重，保留最近 25 条，每条不超过 60 字）。
    ///
    /// 上限由上下文预算决定：记忆要进 system prompt，不能随聊天时长无限增长。
    pub fn remember(&mut self, fact: &str) {
        let f = fact.trim();
        if f.chars().count() < 4 || f == "无" {
            return;
        }
        let f: String = f.chars().take(60).collect();
        if self.facts.iter().any(|x| x == &f) {
            return;
        }
        self.facts.push(f);
        if self.facts.len() > 25 {
            let drop_n = self.facts.len() - 25;
            self.facts.drain(0..drop_n);
        }
    }

    /// 当前关系阶段（由长期记忆条数与心情共同决定）。
    pub fn intimacy(&self) -> &'static str {
        intimacy_text(self.mood, self.facts.len())
    }

    /// 渲染成注入 system prompt 的情绪底色段落。
    pub fn render(&self) -> String {
        render_parts(
            self.mood,
            |k| self.dims.get(k).copied().unwrap_or(0),
            &self.last_reason,
            self.updated_at,
        )
    }
}

/// 关系阶段文案（由衰减后心情与记忆条数计算，供不克隆状态的只读路径直接调用）。
pub(crate) fn intimacy_text(mood: i32, fact_count: usize) -> &'static str {
    if fact_count >= 8 || mood >= 82 {
        "铁瓷死党（已经很熟了，说话像天天在微信置顶唠嗑的真朋友，放松自然，嘴硬心软，不用客套）"
    } else if fact_count >= 3 {
        "常聊熟人（已经混熟了，敢直接开玩笑、互怼吐槽，也会顺嘴关心对方）"
    } else {
        "初识网友（刚加微信聊得不算多，态度随性自然，带点小傲娇）"
    }
}

/// 情绪段落渲染主体：维度数值由 `dim_value` 提供，使借用账本路径无需临时重建 `dims` 表。
pub(crate) fn render_parts<F>(
    mood: i32,
    mut dim_value: F,
    last_reason: &str,
    updated_at: i64,
) -> String
where
    F: FnMut(&str) -> i32,
{
    let mut strong: Vec<(&str, i32)> = DIMS
        .iter()
        .filter_map(|(k, label)| {
            let v = dim_value(k);
            if v >= 12 {
                Some((*label, v))
            } else {
                None
            }
        })
        .collect();
    strong.sort_by_key(|(_, v)| -*v);

    let mut out = format!("当前心情底色：{}（心情值 {}/100）", mood_tone(mood), mood);
    if !strong.is_empty() {
        let labels: Vec<&str> = strong.iter().take(2).map(|(l, _)| *l).collect();
        out.push_str(&format!("\n相对突出的感受：{}", labels.join("、")));
    }
    let reason = last_reason.trim();
    if !reason.is_empty() {
        out.push_str(&format!("\n由来（{}）：{}", time_word(updated_at), reason));
    }
    out.push_str(
        "\n以上只是内在情绪倾向，自然融进说话的温度和分寸即可，不要向用户复述这些数字或把这段描述原样念出来；\
         对方转入正事或新话题时只保留语气温度，不要主动重提旧原因。",
    );
    out
}

/// 把心情数值映射成原创的口语基调短语。
pub fn mood_tone(v: i32) -> &'static str {
    if v >= 78 {
        "心里敞亮"
    } else if v >= 58 {
        "心情松弛"
    } else if v >= 40 {
        "情绪平稳"
    } else if v >= 23 {
        "有点发闷"
    } else {
        "心里很沉"
    }
}

fn time_word(updated_ms: i64) -> &'static str {
    let h = ((now_ms() - updated_ms).max(0) as f64) / 3_600_000.0;
    if h < 4.0 {
        "刚刚"
    } else if h < 24.0 {
        "今天内"
    } else if h < 72.0 {
        "近几天"
    } else {
        "一段时间前"
    }
}

/// 全部会话的情绪状态（按作用域 key 分；serde 结构与历史 `bot-state.json` 兼容）。
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MoodBook {
    pub users: BTreeMap<String, MoodState>,
}

impl MoodBook {
    pub fn get_mut(&mut self, user: &str) -> &mut MoodState {
        let now = now_ms();
        let st = self.users.entry(user.to_string()).or_default();
        st.decay(now);
        st
    }

    pub fn get(&self, user: &str) -> Option<&MoodState> {
        self.users.get(user)
    }

    pub fn len(&self) -> usize {
        self.users.len()
    }

    pub fn is_empty(&self) -> bool {
        self.users.is_empty()
    }

    pub fn set_nickname(&mut self, user: &str, nickname: &str) {
        let n: String = nickname.trim().chars().take(24).collect();
        self.get_mut(user).nickname = n;
    }

    pub fn set_mood(&mut self, user: &str, mood: i32) {
        let now = now_ms();
        let st = self.get_mut(user);
        st.mood = mood.clamp(15, 100);
        st.updated_at = now;
        st.last_decay_at = now;
    }

    pub fn remove_fact(&mut self, user: &str, index: usize) -> bool {
        let Some(st) = self.users.get_mut(user) else {
            return false;
        };
        if index >= st.facts.len() {
            return false;
        }
        st.facts.remove(index);
        true
    }

    pub fn reset_user(&mut self, user: &str) -> bool {
        self.users.remove(user).is_some()
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 心情与长期记忆评估器的 system 提示词（项目原创）。
///
/// 刻意保持角色无关（不含具体角色名/食物/口头禅），因此 `MoodStore` 与任何自定义人设都能共用；
/// 角色称谓与私聊/群聊场景差异由 `MoodStore::judge_messages` 在此段前后拼接。
pub const JUDGE_SYSTEM: &str = r#"你是角色心情与记忆的评估器。请阅读下面给出的一轮微信对话记录，推断「角色本人」（不是用户）在经历这轮互动后的情绪变化，并挑出值得写入长期档案的对方信息。
严格只返回一个 JSON 对象，禁止 markdown 代码块标记和解释性文字，结构如下：
{"moodDelta":0,"dims":{"happy":0,"calm":0,"sweet":0,"heartache":0,"worry":0,"sad":0,"jealous":0},"reason":"","confidence":80,"memory_fact":"","nickname":""}

评估口径：
A. 七个维度分别是 happy=开心、calm=踏实、sweet=甜蜜、heartache=心疼、worry=担心、sad=难过、jealous=吃醋。moodDelta 表示整体心情增减（取值 -8 到 8），单维增量控制在 -12 到 12 之间，日常普通互动的幅度多在 ±3 以内，没有变化就填 0。
B. 对方身体不适、熬夜硬撑、工作受挫或受委屈时，角色应关心对方：heartache 与 worry 适度增加（1~5），moodDelta 小幅为负（轻微疲惫 -1~-2，明显受苦 -3~-5）。
C. 被真诚夸赞、收到关心或善意、分享好消息、关系升温时，happy/calm/sweet 适度上升，moodDelta 为正（+1~+4）；吃饭、睡觉、平安到家这类例行报备属于生活常态，moodDelta 以 0 为主，个别维度最多微调 1，不要逢事就加分。
D. 互起外号、开玩笑打趣属于关系亲近的互动，不要因此扣减整体心情，happy 或 sweet 还可小幅增加（1~3）。jealous 只在对方明显偏爱其他 AI 或他人、且按角色性格会吃醋时给小幅正值（1~4），否则保持 0。
E. reason 写一句不超过 40 字的过去式中文短句，说明「对方做了什么或说了什么，让角色有什么感受」，不用括号动作，不用现在时。
F. memory_fact 只沉淀关于对方本人的长期有效信息：只收隔两周再看仍然有用的稳定性格、长期偏好、健康状况、身份背景或双方明确约定，用第三人称写一句短事实（不超过 60 字）。已在【已有长期记忆】里出现过的同义内容不要重复写，填 ""；某天吃了什么、临时几点睡、角色单方面的猜测或劝说一律不收。尤其注意：不要把角色自己的人设喜好与口头习惯（你爱吃什么、你怕什么、你的背景设定）当成对方的事实写进 memory_fact。
G. nickname 仅在对方本轮明确告诉你希望被怎么称呼（小名或昵称）时填写该称呼（不超过 24 字），其余情况填空字符串 ""。
"#;

/// 心情判断解析结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JudgeResult {
    pub mood_delta: i32,
    pub dims: BTreeMap<String, i32>,
    pub reason: String,
    pub memory_fact: String,
    pub nickname: String,
}

/// 从模型输出里提取首个 `{` 到末个 `}` 之间的 JSON 并解析字段（缺字段给默认值，垃圾输入返回 None）。
pub fn parse_judge(raw: &str) -> Option<JudgeResult> {
    let a = raw.find('{')?;
    let b = raw.rfind('}')?;
    if b <= a {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&raw[a..=b]).ok()?;

    let mut dims = BTreeMap::new();
    if let Some(d) = v.get("dims").and_then(|x| x.as_object()) {
        for (k, _) in DIMS {
            if let Some(n) = d.get(*k).and_then(|x| x.as_i64()) {
                dims.insert((*k).to_string(), n as i32);
            }
        }
    }

    Some(JudgeResult {
        mood_delta: v.get("moodDelta").and_then(|x| x.as_i64()).unwrap_or(0) as i32,
        dims,
        reason: v
            .get("reason")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        memory_fact: v
            .get("memory_fact")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        nickname: v
            .get("nickname")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .trim()
            .chars()
            .take(24)
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_state_is_not_cold() {
        let s = MoodState::default();
        assert!(s.mood >= 60, "初始心情不该是冰冷的: {}", s.mood);
        assert_eq!(*s.dims.get("happy").unwrap(), 15);
        assert_eq!(s.facts.len(), 0);
    }

    #[test]
    fn apply_moves_mood_and_dims() {
        let mut s = MoodState::default();
        let mut d = BTreeMap::new();
        d.insert("heartache".to_string(), 5);
        let before = s.mood;
        s.apply(-3, &d, "对方说加班到很晚，我当时有点心疼");
        assert_eq!(s.mood, before - 3, "中段区间软膝阻尼为 1，线性生效");
        assert_eq!(*s.dims.get("heartache").unwrap(), 5);
        assert!(s.last_reason.contains("心疼"));
    }

    #[test]
    fn mood_clamps_to_range() {
        let mut s = MoodState::default();
        for _ in 0..200 {
            s.apply(-8, &BTreeMap::new(), "x");
        }
        assert!(s.mood >= 15, "不能跌破下限 15: {}", s.mood);
        for _ in 0..200 {
            s.apply(8, &BTreeMap::new(), "x");
        }
        assert!(s.mood <= 100, "不能超过上限 100: {}", s.mood);
    }

    #[test]
    fn positive_delta_damps_near_ceiling() {
        let mut s = MoodState {
            mood: 90,
            ..Default::default()
        };
        s.apply(6, &BTreeMap::new(), "x");
        assert!(
            (91..96).contains(&s.mood),
            "接近满分时正向步长被压缩但不归零: {}",
            s.mood
        );
    }

    #[test]
    fn negative_delta_damps_near_floor() {
        let mut s = MoodState {
            mood: 30,
            ..Default::default()
        };
        s.apply(-6, &BTreeMap::new(), "x");
        assert!(
            (20..30).contains(&s.mood),
            "接近下限时负向步长被压缩但不触底: {}",
            s.mood
        );
    }

    #[test]
    fn soft_knee_is_monotonic_for_input_delta() {
        let mut a = MoodState {
            mood: 85,
            ..Default::default()
        };
        let mut b = a.clone();
        a.apply(2, &BTreeMap::new(), "");
        b.apply(6, &BTreeMap::new(), "");
        assert!(b.mood >= a.mood);
    }

    #[test]
    fn decay_pulls_mood_back_to_baseline_from_both_sides() {
        let now = now_ms();
        let mut low = MoodState {
            mood: 30,
            last_decay_at: now - 10 * 60 * 60 * 1000,
            ..Default::default()
        };
        low.decay(now);
        assert_eq!(
            low.mood, 49,
            "基线 68、半衰期 10h：30 与 68 差 38，半程后剩 19 -> 49"
        );

        let mut high = MoodState {
            mood: 90,
            last_decay_at: now - 10 * 60 * 60 * 1000,
            ..Default::default()
        };
        high.decay(now);
        assert_eq!(high.mood, 79, "90 高于基线 68 距离 22，半衰后剩 11 -> 79");
    }

    #[test]
    fn dims_have_independent_decay_rates() {
        let now = now_ms();
        let mut s = MoodState::default();
        s.dims.insert("jealous".into(), 60);
        s.dims.insert("heartache".into(), 60);
        s.last_decay_at = now - 2 * 60 * 60 * 1000;
        s.decay(now);
        let j = s.dims["jealous"];
        let h = s.dims["heartache"];
        assert!(
            j < h,
            "吃醋（半衰 1h）应比心疼（半衰 4h）衰减更快: jealous={j} heartache={h}"
        );
        assert!((12..=18).contains(&j), "吃醋两小时后剩约 1/4: {j}");
        assert!((39..46).contains(&h), "心疼两小时后剩约 1/sqrt(2): {h}");
    }

    #[test]
    fn single_turn_dim_delta_is_capped() {
        let mut s = MoodState::default();
        let mut d = BTreeMap::new();
        d.insert("sad".to_string(), 50);
        s.apply(0, &d, "x");
        assert_eq!(*s.dims.get("sad").unwrap(), 12, "单轮单维最多 +12");
    }

    #[test]
    fn decay_is_noop_within_a_minute() {
        let mut s = MoodState {
            mood: 40,
            ..Default::default()
        };
        let before = s.mood;
        s.decay(now_ms());
        assert_eq!(s.mood, before, "一分钟内不衰减，避免连发两条消息一直掉心情");
    }

    #[test]
    fn intimacy_grows_with_memories() {
        let mut s = MoodState::default();
        assert!(s.intimacy().contains("初识"));
        for i in 0..3 {
            s.remember(&format!("对方喜欢喝{i}号奶茶"));
        }
        assert!(s.intimacy().contains("熟人"), "3 条记忆该混熟了");
        for i in 0..6 {
            s.remember(&format!("对方习惯{i}点睡"));
        }
        assert!(s.intimacy().contains("铁瓷"), "8 条以上该是死党口吻");
    }

    #[test]
    fn remember_dedups_and_caps() {
        let mut s = MoodState::default();
        s.remember("对方叫小明");
        s.remember("对方叫小明");
        assert_eq!(s.facts.len(), 1, "完全相同的要跳过");
        for i in 0..40 {
            s.remember(&format!("事实编号{i}号内容"));
        }
        assert_eq!(s.facts.len(), 25, "记忆条目要有上限，否则吃光上下文预算");
        assert!(s.facts.last().unwrap().contains("39"), "该丢最老的");
    }

    #[test]
    fn remember_skips_junk() {
        let mut s = MoodState::default();
        s.remember("无");
        s.remember("");
        s.remember("啊");
        assert!(s.facts.is_empty(), "空/无/过短的不收");
    }

    #[test]
    fn render_has_value_and_tone_and_no_recital_guard() {
        let s = MoodState::default();
        let r = s.render();
        assert!(r.contains("心情值"), "{r}");
        assert!(r.contains("72"), "{r}");
        assert!(
            r.contains("不要向用户复述这些数字"),
            "必须告诉模型别复述设定数值: {r}"
        );
    }

    #[test]
    fn render_lists_strong_dims_only() {
        let mut s = MoodState::default();
        s.dims.insert("jealous".into(), 3);
        s.dims.insert("heartache".into(), 30);
        let r = s.render();
        assert!(r.contains("心疼"), "{r}");
        assert!(!r.contains("吃醋"), "弱维度列出来是噪音: {r}");
    }

    #[test]
    fn book_creates_state_on_demand() {
        let mut b = MoodBook::default();
        assert!(b.is_empty());
        let _ = b.get_mut("wxid_a");
        assert_eq!(b.len(), 1);
        let _ = b.get_mut("wxid_a");
        assert_eq!(b.len(), 1);
    }

    #[test]
    fn book_roundtrips_through_json() {
        let mut b = MoodBook::default();
        b.get_mut("wxid_a").mood = 55;
        b.get_mut("wxid_a").remember("对方喜欢蓝色");
        let text = serde_json::to_string(&b).unwrap();
        let back: MoodBook = serde_json::from_str(&text).unwrap();
        assert_eq!(back.get("wxid_a").unwrap().mood, 55);
        assert_eq!(back.get("wxid_a").unwrap().facts.len(), 1);
    }

    #[test]
    fn missing_fields_default_gracefully() {
        let old = r#"{"users":{"wxid_a":{"mood":66}}}"#;
        let b: MoodBook = serde_json::from_str(old).expect("旧格式要能读");
        let s = b.get("wxid_a").unwrap();
        assert_eq!(s.mood, 66);
        assert!(!s.last_reason.is_empty());
        assert_eq!(s.facts.len(), 0);
        assert_eq!(s.dims.len(), DIMS.len());
    }

    #[test]
    fn judge_prompt_is_original_and_has_json_schema() {
        for key in [
            "\"moodDelta\"",
            "\"happy\"",
            "\"calm\"",
            "\"sweet\"",
            "\"heartache\"",
            "\"worry\"",
            "\"sad\"",
            "\"jealous\"",
            "\"reason\"",
            "\"memory_fact\"",
            "\"nickname\"",
        ] {
            assert!(JUDGE_SYSTEM.contains(key), "judge 提示词缺少输出键 {key}");
        }
        for phrase in [
            "例行报备",
            "起外号",
            "两周",
            "不要把角色自己的人设喜好与口头习惯",
        ] {
            assert!(
                JUDGE_SYSTEM.contains(phrase),
                "judge 提示词缺少口径 {phrase}"
            );
        }
    }

    #[test]
    fn parse_judge_handles_clean_json() {
        let raw = r#"{"moodDelta":-3,"dims":{"happy":0,"calm":1,"sweet":0,"heartache":5,"worry":3,"sad":0,"jealous":0},"reason":"对方说加班到很晚，我当时有点心疼","memory_fact":"对方经常加班到十一点"}"#;
        let r = parse_judge(raw).expect("合法 JSON 必须能解析");
        assert_eq!(r.mood_delta, -3);
        assert_eq!(*r.dims.get("heartache").unwrap(), 5);
        assert!(r.reason.contains("心疼"));
        assert!(r.memory_fact.contains("加班"));
    }

    #[test]
    fn parse_judge_tolerates_surrounding_text() {
        let raw = "好的，这是判断结果：\n```json\n{\"moodDelta\":2,\"dims\":{},\"reason\":\"对方夸我，我当时挺高兴\",\"memory_fact\":\"\"}\n```\n希望有帮助！";
        let r = parse_judge(raw).expect("带前后缀也要能解析");
        assert_eq!(r.mood_delta, 2);
        assert!(r.reason.contains("高兴"));
    }

    #[test]
    fn parse_judge_returns_none_on_garbage() {
        assert!(parse_judge("完全不是 JSON").is_none());
        assert!(parse_judge("").is_none());
        assert!(parse_judge("{不是合法的}").is_none());
    }

    #[test]
    fn parse_judge_fills_missing_fields() {
        let r = parse_judge(r#"{"moodDelta":1}"#).expect("只有 moodDelta 也要能解析");
        assert_eq!(r.mood_delta, 1);
        assert!(r.dims.is_empty());
        assert!(r.reason.is_empty());
        assert!(r.memory_fact.is_empty());
    }

    #[test]
    fn judge_result_applies_to_state() {
        let mut s = MoodState::default();
        let before = s.mood;
        let r = parse_judge(r#"{"moodDelta":-4,"dims":{"heartache":6},"reason":"对方说被领导骂了，我当时心里一揪"}"#).unwrap();
        s.apply(r.mood_delta, &r.dims, &r.reason);
        assert!(s.mood < before, "对方倾诉坏消息时角色关心对方");
        assert!(!s.render().contains("心疼"), "6 分还太弱，不该列出");
        for _ in 0..2 {
            s.apply(0, &r.dims, "");
        }
        assert!(s.render().contains("心疼"), "累积到 18 分该出现了");
    }

    #[test]
    fn parse_judge_extracts_nickname_and_book_edits_work() {
        let raw = r#"{"moodDelta":1,"dims":{},"reason":"互认称呼","memory_fact":"","nickname":"  阿哲  "}"#;
        let r = parse_judge(raw).unwrap();
        assert_eq!(r.nickname, "阿哲");

        let mut b = MoodBook::default();
        b.set_nickname("wxid_u", "小陈");
        b.set_mood("wxid_u", 88);
        b.get_mut("wxid_u").remember("喜欢喝美式");
        b.get_mut("wxid_u").remember("怕冷穿多一点");
        assert_eq!(b.get("wxid_u").unwrap().nickname, "小陈");
        assert_eq!(b.get("wxid_u").unwrap().mood, 88);
        assert!(b.remove_fact("wxid_u", 0));
        assert!(!b.remove_fact("wxid_u", 99));
        assert_eq!(b.get("wxid_u").unwrap().facts, vec!["怕冷穿多一点"]);
        assert!(b.reset_user("wxid_u"));
        assert!(!b.reset_user("wxid_u"));
    }

    /// 优化前 `decay` 的参考实现：无条件 `insert` 覆盖（缺失键补插），用于对拍。
    fn reference_decay(st: &mut MoodState, now: i64) {
        let age_min = ((now - st.last_decay_at).max(0) as f64) / 60_000.0;
        if age_min < 1.0 {
            return;
        }

        let remain = 2f64.powf(-age_min / MOOD_HALF_LIFE_MIN);
        let cur = st.mood as f64;
        st.mood = (BASELINE_MOOD + (cur - BASELINE_MOOD) * remain).round() as i32;

        for (k, _) in DIMS {
            let v = st.dims.get(*k).copied().unwrap_or(0).max(0) as f64;
            let keep = 2f64.powf(-age_min / dim_half_life_min(k));
            st.dims.insert((*k).to_string(), (v * keep).round() as i32);
        }

        st.last_decay_at = now;
    }

    struct TestLcg(u64);

    impl TestLcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }

        fn range_i32(&mut self, lo: i32, hi: i32) -> i32 {
            lo + (self.next_u64() % ((hi - lo + 1) as u64)) as i32
        }
    }

    #[test]
    fn decay_matches_reference_and_pure_helpers_matrix() {
        let mut rng = TestLcg(0x9e37_79b9_7f4a_7c15);
        let base_ms: i64 = 1_800_000_000_000;
        let moods = [15, 30, 49, 67, 68, 69, 72, 81, 82, 99, 100];
        let reasons = [
            "刚上线，心情平静踏实",
            "",
            "   ",
            "  对方夸了我一句  ",
            "加班到很晚，我有点心疼",
        ];
        let offsets_ms: [i64; 12] = [
            -120_000,
            -1,
            0,
            1,
            59_999,
            60_000,
            60_001,
            120_000,
            3_600_000,
            9_999_999,
            36_000_000,
            172_800_000,
        ];

        let mut states = Vec::with_capacity(50);
        for i in 0..50 {
            let mood = if i % 5 == 2 {
                68
            } else {
                moods[i % moods.len()]
            };
            let mut dims = BTreeMap::new();
            match i % 5 {
                0 => {} // 全部维度缺键
                1 => {
                    dims.insert("happy".to_string(), rng.range_i32(-20, 120));
                    dims.insert("worry".to_string(), rng.range_i32(-20, 120));
                }
                2 => {
                    // 全部已收敛到 0 且 mood 恰在基线：覆盖「键存在且值不变」跳过写入分支。
                    for (k, _) in DIMS {
                        dims.insert((*k).to_string(), 0);
                    }
                }
                3 => {
                    for (k, _) in DIMS {
                        dims.insert((*k).to_string(), rng.range_i32(-30, 120));
                    }
                    dims.insert("unknown_extra".to_string(), 77);
                    dims.insert("another_unknown".to_string(), -3);
                }
                _ => {
                    for (k, _) in DIMS {
                        if rng.next_u64().is_multiple_of(2) {
                            dims.insert((*k).to_string(), rng.range_i32(-10, 110));
                        }
                    }
                    dims.insert("custom_dim".to_string(), 42);
                }
            }
            let last_decay_at = base_ms + (i as i64) * 987_654;
            let mut st = MoodState {
                mood,
                dims,
                last_reason: reasons[i % reasons.len()].to_string(),
                updated_at: last_decay_at - 5_000,
                last_decay_at,
                facts: (0..(i % 12)).map(|j| format!("事实 {i}-{j}")).collect(),
                nickname: format!("昵称{i}"),
            };
            if i % 7 == 0 {
                st.last_reason = " \n\t ".to_string();
            }
            states.push(st);
        }

        for st in &states {
            for off in offsets_ms {
                let now = st.last_decay_at + off;
                let mut expected = st.clone();
                reference_decay(&mut expected, now);

                let mut actual = st.clone();
                actual.decay(now);

                assert_eq!(actual.mood, expected.mood, "mood 标量不一致");
                assert_eq!(actual.dims, expected.dims, "dims 键值不一致");
                assert_eq!(
                    actual.dims.keys().collect::<Vec<_>>(),
                    expected.dims.keys().collect::<Vec<_>>(),
                    "dims 键集合必须一致（含缺失键补齐与未知键保留）"
                );
                assert_eq!(actual.last_decay_at, expected.last_decay_at);
                assert_eq!(
                    serde_json::to_string(&actual).unwrap(),
                    serde_json::to_string(&expected).unwrap(),
                    "整体序列化必须逐字节相等"
                );

                assert_eq!(
                    st.decayed_mood(now),
                    expected.mood,
                    "decayed_mood 纯计算不一致"
                );
                for (k, _) in DIMS {
                    assert_eq!(
                        st.decayed_dim(k, now),
                        expected.dims.get(*k).copied().unwrap_or(0),
                        "decayed_dim({k}) 纯计算不一致"
                    );
                }
            }
        }
    }

    #[test]
    fn render_parts_matches_render_byte_for_byte() {
        let wall_now = now_ms();
        let moods = [14, 15, 22, 23, 39, 40, 57, 58, 77, 78, 100];
        let time_offsets: [i64; 5] = [
            60_000,
            3_600_000 + 123_456,
            5 * 3_600_000 + 234_567,
            30 * 3_600_000 + 345_678,
            80 * 3_600_000 + 456_789,
        ];
        let reasons = [
            "",
            "  \n\t ",
            "对方今晚加班到十点，我有点心疼他",
            "  首尾空白会被去掉：一起吃了火锅  ",
        ];

        for &mood in &moods {
            for pattern in 0..5 {
                let mut dims = BTreeMap::new();
                match pattern {
                    0 => {} // 缺键
                    1 => {
                        // 同分检验稳定排序后标签顺序与 DIMS 一致
                        for (k, _) in DIMS {
                            dims.insert((*k).to_string(), 50);
                        }
                    }
                    2 => {
                        dims.insert("happy".to_string(), 11);
                        dims.insert("calm".to_string(), 12);
                        dims.insert("sweet".to_string(), 13);
                        dims.insert("sad".to_string(), -40);
                        dims.insert("jealous".to_string(), 88);
                    }
                    3 => {
                        dims.insert("heartache".to_string(), 33);
                        dims.insert("worry".to_string(), 33);
                        dims.insert("custom_not_dim".to_string(), 999);
                    }
                    _ => {
                        for (k, _) in DIMS {
                            dims.insert((*k).to_string(), 0);
                        }
                    }
                }
                for &reason in &reasons {
                    for &t_off in &time_offsets {
                        // t_off 均远离 4h/24h/72h 时间词档位边界，连续紧挨调用不会跨档跳变。
                        let updated_at = wall_now - t_off;
                        let s = MoodState {
                            mood,
                            dims: dims.clone(),
                            last_reason: reason.to_string(),
                            updated_at,
                            last_decay_at: updated_at,
                            facts: Vec::new(),
                            nickname: String::new(),
                        };

                        let via_parts = render_parts(
                            s.mood,
                            |k| s.dims.get(k).copied().unwrap_or(0),
                            &s.last_reason,
                            s.updated_at,
                        );
                        assert_eq!(via_parts.as_bytes(), s.render().as_bytes());

                        let arr: [i32; DIMS.len()] = std::array::from_fn(|idx| {
                            s.dims.get(DIMS[idx].0).copied().unwrap_or(0)
                        });
                        let via_arr = render_parts(
                            s.mood,
                            |k| {
                                DIMS.iter()
                                    .position(|(dk, _)| *dk == k)
                                    .and_then(|idx| arr.get(idx).copied())
                                    .unwrap_or(0)
                            },
                            &s.last_reason,
                            s.updated_at,
                        );
                        assert_eq!(via_arr.as_bytes(), s.render().as_bytes());

                        for age_ms in [30_000_i64, 5 * 3_600_000] {
                            let now = updated_at + age_ms;
                            let mut decayed = s.clone();
                            decayed.decay(now);
                            let decayed_direct = decayed.render();
                            let decayed_parts = render_parts(
                                s.decayed_mood(now),
                                |k| s.decayed_dim(k, now),
                                &s.last_reason,
                                s.updated_at,
                            );
                            assert_eq!(decayed_parts.as_bytes(), decayed_direct.as_bytes());
                            if age_ms < 60_000 {
                                assert_eq!(decayed_parts.as_bytes(), via_parts.as_bytes());
                            }
                        }
                    }
                }
            }
        }
    }
}
