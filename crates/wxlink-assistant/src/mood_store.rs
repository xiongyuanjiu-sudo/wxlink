//! 实例化心情与长期记忆存储，以及私聊/群聊作用域的物理隔离。
//!
//! # 为什么需要这个模块（替代旧 `mood` 全局账本）
//!
//! 旧 `crate::mood` 用进程级 `static BOOK` + `static STATE_PATH: OnceLock` 保存状态，
//! 路径一旦绑定全进程不可改，多账号/测试/预览互相踩文件；同时旧调用方用
//! `book.get_mut(target)` 做只读预览，会在内存账本里插入默认用户并改掉衰减时间。
//! 群聊分支还曾拿发言者 wxid 去私聊账本捞 `facts`/`nickname` 塞进群 prompt，
//! 把病史、私密昵称直接泄漏到群里。
//!
//! 这里把账本改成显式路径的实例（[`MoodStore`]），由上层运行时持有并用锁保护：
//!
//! 1. 不碰任何 `static`，每个实例只读写自己 `open` 的路径；
//! 2. 所有只读接口只查 `BTreeMap::get`，绝不调用 `get_mut`、不改内存、不写盘；
//! 3. 群聊 key 统一带 `group:` 前缀，且 [`MoodStore::state_block_for`] 只收
//!    `&MemoryScope`（不收 `speaker_id`），从函数签名上杜绝跨作用域读私聊；
//! 4. judge prompt 人设名参数化（不写死某个角色或「伴侣」身份），模型原始返回
//!    走 [`parse_judge_raw`] 直接解析，不经过聊天回复的 500 字截断；
//! 5. `generation` 作为「重置保护代数」：`reset` / `reload` 时递增，排队中的旧
//!    judge 任务回来发现代数变了就整单丢弃，防止刚清空的记忆被旧任务写回。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::context::StateBlock;
use crate::mood::{
    intimacy_text, mood_tone, render_parts, JudgeResult, MoodBook, MoodState, JUDGE_SYSTEM,
};

/// 记忆/心情的归属作用域。
///
/// 私聊和群聊共用一张 `MoodBook.users` 表，但通过 **key 命名空间** 物理隔开：
/// - 私聊 key 是裸 `peer`（wxid），与旧 `bot-state.json` 和 `bot_mood` 的 `target` 完全兼容；
/// - 群聊 key 是 `group:<room>`，永远不会等于某个群友的裸 wxid。
///
/// `account` 字段记录归属账号，不拼进 `key()`：账号之间的文件隔离由运行时给每个账号
/// 传入各自的 `bot-state.json` 路径保证，这样单账号文件里的 key 仍是旧工具认识的裸 wxid。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MemoryScope {
    /// 一对一私聊：`peer` 为对端 wxid。
    Private {
        /// 本机账号标识（用于归属记录，不影响 key 兼容格式）。
        account: String,
        /// 对端私聊 wxid。
        peer: String,
    },
    /// 多人群聊：只读写 `group:<room>` 这一条群自身状态，不读写任何私聊条目。
    Group {
        /// 本机账号标识（用于归属记录，不影响 key 兼容格式）。
        account: String,
        /// 群 room id（如 `123@chatroom`）。
        room: String,
    },
}

impl MemoryScope {
    /// 构造私聊作用域。
    pub fn private(account: impl Into<String>, peer: impl Into<String>) -> Self {
        Self::Private {
            account: account.into(),
            peer: peer.into(),
        }
    }

    /// 构造群聊作用域（`room` 首尾空白在构造与生成 key 时都会去掉）。
    pub fn group(account: impl Into<String>, room: impl Into<String>) -> Self {
        Self::Group {
            account: account.into(),
            room: room.into(),
        }
    }

    /// 账本 `users` 表里的存储键。
    ///
    /// - `Private` 原样返回 `peer`（保持与旧 `bot-state.json` key、GUI `bot_mood`
    ///   参数 `target` 一致；账号隔离由绑定的数据文件路径负责）；
    /// - `Group` 返回 `group:<room>`（`room` 先去首尾空白），独立命名空间。
    pub fn key(&self) -> String {
        match self {
            Self::Private { peer, .. } => peer.clone(),
            Self::Group { room, .. } => format!("group:{}", room.trim()),
        }
    }
}

/// 实例化的心情与记忆账本（只绑定显式路径，不绑定全局状态）。
///
/// # 落盘失败语义
///
/// 内存修改与写盘是两步：所有写方法都是先改内存 `book`，再调 [`MoodStore::save`]。
/// 若落盘失败返回 `Err(中文原因)`，此时**内存已经更新**，后续任意一次 `save`（或下一次
/// 成功的写操作）会把最新内存状态完整写入磁盘。读取方据此知道「内存已生效、磁盘未落盘」，
/// 而不会像旧 `mood::save` 那样静默吞掉错误。
#[derive(Debug)]
pub struct MoodStore {
    path: PathBuf,
    book: MoodBook,
    load_warning: Option<String>,
    /// 重置保护代数：只在 `reset` 和 `reload` 时递增（见 [`MoodStore::generation`] 文档）。
    generation: u64,
}

impl MoodStore {
    /// 从指定路径打开账本。
    ///
    /// - 文件不存在：空账本，`load_warning = None`（不创建文件，等第一次写操作才落盘）；
    /// - 文件存在但读取/解析失败：空账本，`load_warning = Some(含路径的中文原因)`，
    ///   **启动时绝不覆盖原文件**（给用户留着手动抢救损坏 JSON 的机会），
    ///   直到真正发生写操作触发 `save` 时才写入新内容。
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        match load_book_from(&path) {
            Ok(book) => Self {
                path,
                book,
                load_warning: None,
                generation: 0,
            },
            Err(warning) => Self {
                path,
                book: MoodBook::default(),
                load_warning: Some(warning),
                generation: 0,
            },
        }
    }

    /// 本实例绑定的状态文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 启动（或上次加载）时的非致命告警；正常加载为 `None`。
    pub fn load_warning(&self) -> Option<&str> {
        self.load_warning.as_deref()
    }

    /// 当前重置保护代数（初始为 0，每次 `reset` / 成功 `reload` 加 1）。
    ///
    /// # 为什么手动改昵称/加记忆不递增它
    ///
    /// 后台排队的 judge 任务在入队时记下 `generation`，回来后传给
    /// [`MoodStore::apply_judged`] 的 `expected_generation`。如果把「改一个昵称」
    /// 也算代数变化，会把本来正常的心情 delta 一并废掉；而昵称/单条记忆的修改可以
    /// 顺序合并。只有 `reset`（整份清空）和 `reload`（整份替换）会让旧任务基于的
    /// 前提完全失效，所以只在这两处递增。
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 只读访问底层账本（绝不暴露 `&mut MoodBook`，防止调用方绕开代数与落盘规则）。
    pub fn book(&self) -> &MoodBook {
        &self.book
    }

    /// 原子落盘：先建父目录，再写 `<path 去掉 .json 后>.json.tmp` 并 `rename` 替换。
    ///
    /// # 为什么先 `create_dir_all`
    ///
    /// 若父目录不存在时直接 `write`，账号数据目录还没建就会写失败；这里显式建目录并返回 IO 错误，
    /// 表现成「心情怎么都不保存」。这里把父目录创建和每一步 IO 错误都显式返回。
    pub fn save(&self) -> Result<(), String> {
        let text = serde_json::to_string_pretty(&self.book)
            .map_err(|e| format!("序列化心情状态失败（{}）：{e}", self.path.display()))?;

        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("创建心情状态目录失败（{}）：{e}", parent.display()))?;
            }
        }

        // 与旧 mood::save 保持同一个临时文件命名约定（bot-state.json -> bot-state.json.tmp）。
        let tmp = self.path.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, text) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "写入心情状态临时文件失败（{}）：{e}",
                tmp.display()
            ));
        }
        if let Err(e) = std::fs::rename(&tmp, &self.path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "替换心情状态文件失败（{}）：{e}",
                self.path.display()
            ));
        }
        Ok(())
    }

    /// 从磁盘重新加载并替换内存账本，成功后 `generation += 1` 并使 `load_warning` 清零。
    ///
    /// 若磁盘文件不存在，视为加载空账本成功；若读取/解析失败则返回 `Err`，
    /// **保留现有内存账本不变**（避免一次磁盘抖动把内存里已有的好状态清空），也不递增代数。
    pub fn reload(&mut self) -> Result<(), String> {
        match load_book_from(&self.path) {
            Ok(book) => {
                self.book = book;
                self.load_warning = None;
                self.generation += 1;
                Ok(())
            }
            Err(warning) => Err(warning),
        }
    }

    /// 只读生成给聊天 prompt 用的状态块（带时间衰减视图，但零副作用）。
    ///
    /// - `Private`：按裸 wxid key 查账本；不存在时用默认 `MoodState` 计算，
    ///   返回 `Some(StateBlock)`，但**绝不把默认状态插进 `book`**。
    /// - `Group`：只查 `group:<room>` 这一条群自身 key，不接收也不查询任何群友私聊 wxid。
    ///   群 key 不存在时返回 `None`（群聊默认不带个人心情段落）；存在时返回群自身的
    ///   心情、群记忆、群昵称和群亲密度（群状态是这个群作用域自己的状态，与私聊无关）。
    ///
    /// 已存在条目直接借用账本在栈上计算衰减视图，不克隆整棵 `MoodState`，原账本和磁盘保持原样。
    pub fn state_block_for(&self, scope: &MemoryScope, now_ms: i64) -> Option<StateBlock> {
        let key = scope.key();
        if let Some(st_ref) = self.book.users.get(&key) {
            let mood_val = st_ref.decayed_mood(now_ms);
            return Some(StateBlock {
                mood: render_parts(
                    mood_val,
                    |k| st_ref.decayed_dim(k, now_ms),
                    &st_ref.last_reason,
                    st_ref.updated_at,
                ),
                memories: st_ref.facts.clone(),
                intimacy: intimacy_text(mood_val, st_ref.facts.len()).to_string(),
                nickname: st_ref.nickname.clone(),
            });
        }

        match scope {
            MemoryScope::Private { .. } => {
                // 缺省分支保留 default 内部真实 now_ms 初始时间戳，再按参数时间衰减，与原 unwrap_or_default 一致。
                let mut st = MoodState::default();
                st.decay(now_ms);
                let mood = st.render();
                let intimacy = st.intimacy().to_string();
                Some(StateBlock {
                    mood,
                    memories: st.facts,
                    intimacy,
                    nickname: st.nickname,
                })
            }
            MemoryScope::Group { .. } => None,
        }
    }

    /// 只读取某作用域已有的长期记忆与约定昵称（供 judge 组包用）。
    ///
    /// 不存在时返回 `(Vec::new(), String::new())`，不触发默认项插入，也不写盘。
    pub fn facts_and_nickname(&self, scope: &MemoryScope) -> (Vec<String>, String) {
        match self.book.users.get(&scope.key()) {
            Some(st) => (st.facts.clone(), st.nickname.clone()),
            None => (Vec::new(), String::new()),
        }
    }

    /// 应用一轮后台 judge 的结果，并按代数防旧任务回写。
    ///
    /// - `expected_generation` 为 `Some(g)` 且 `g != self.generation` 时，直接返回
    ///   `Ok(false)`：不改内存、不写盘、不递增代数（说明任务入队后发生过 `reset`/`reload`）。
    /// - 否则在对应 `scope.key()` 上应用心情衰减、`apply` 增减、`remember` 长期记忆
    ///   （内部已做 ≥4 字、≤60 字、去重、25 条上限）与非空昵称（去空白、≤24 字，空不覆盖）。
    /// - 成功后 `generation` 不变，调 `save()` 落盘：只有写盘成功才返回 `Ok(true)`；
    ///   写盘失败返回 `Err`（内存已更新，下次成功 save 会落盘）。
    pub fn apply_judged(
        &mut self,
        scope: &MemoryScope,
        result: &JudgeResult,
        now_ms: i64,
        expected_generation: Option<u64>,
    ) -> Result<bool, String> {
        if let Some(g) = expected_generation {
            if g != self.generation {
                return Ok(false);
            }
        }

        let key = scope.key();
        let st = self.book.users.entry(key).or_insert_with(|| MoodState {
            updated_at: now_ms,
            last_decay_at: now_ms,
            ..Default::default()
        });

        st.decay(now_ms);
        st.apply(result.mood_delta, &result.dims, &result.reason);

        if !result.memory_fact.trim().is_empty() {
            // remember 内部已去空白、滤掉「无」和 <4 字短句、截 60 字并去重，直接委托即可。
            st.remember(&result.memory_fact);
        }

        let nick: String = result.nickname.trim().chars().take(24).collect();
        if !nick.is_empty() {
            st.nickname = nick;
        }

        // apply 内部使用本机 wall-clock 覆写了 updated_at/last_decay_at；
        // 统一回调用方传入的逻辑时间 now_ms，保证账本时间轴一致、不会二次重复衰减。
        st.updated_at = now_ms;
        st.last_decay_at = now_ms;

        self.save()?;
        Ok(true)
    }

    /// 构造一轮心情/记忆判断的消息（system + user），人设名与场景完全参数化。
    ///
    /// - `persona_name` 去空白后非空则写「你是「{persona_name}」」，为空写「你是用户的微信 AI 助手」；
    ///   不写死任何角色名、食物、口头禅或「伴侣」身份，也不把角色自身人设写进对方记忆。
    /// - 群聊 system 明确要求只记本轮发言者或本群共同约定的事实、严禁张冠李戴和私聊信息；
    ///   私聊明确是一对一私聊场景。
    /// - user 里带本轮发言人、现有昵称、最近 12 条已有记忆（借用原账本尾部切片）、当前心情参考
    ///   （按 `now_ms` 只读算出衰减值，不克隆账本条目）、编号的多条对方发言（每条 ≤800 字）以及
    ///   实际发出的回复（支持人工审批改字后的最终文本，≤800 字）。
    pub fn judge_messages(
        &self,
        scope: &MemoryScope,
        persona_name: &str,
        speaker_label: &str,
        user_texts: &[String],
        reply_text: &str,
        now_ms: i64,
    ) -> Vec<wxlink_ai::llm::ChatMessage> {
        let role_trim = persona_name.trim();
        let role_head = take_chars(role_trim, 40);
        let role_line = if role_head.is_empty() {
            "你是用户的微信 AI 助手".to_string()
        } else {
            format!("你是「{role_head}」")
        };

        let scope_rule = match scope {
            MemoryScope::Group { .. } => {
                "场景说明：这是多人群聊场景。memory_fact 只记录明确属于本轮发言人或本群共同约定的事实，\
                 严禁张冠李戴到别的群友身上，也不要写入群外私聊信息；涉及具体群友的事实用第三人称写明是谁。\n"
            }
            MemoryScope::Private { .. } => {
                "场景说明：这是一对一私聊场景。memory_fact 记录关于对方本人的长期稳定事实或双方约定。\n"
            }
        };

        // 规则主体统一引用共享原创 JUDGE_SYSTEM，避免两份提示词漂移或重复维护；此处只加角色称谓与场景差异。
        let system = format!(
            "{role_line}，你正在评估这个角色刚经历一轮微信对话后的心情与长期记忆变化。\n\n{JUDGE_SYSTEM}\n\n{scope_rule}"
        );

        let mut user = String::new();
        let label = take_chars(speaker_label.trim(), 64);
        if !label.is_empty() {
            user.push_str(&format!("【本轮发言人】：{label}\n"));
        }

        let st_opt = self.book.users.get(&scope.key());
        let nickname = st_opt.map_or("", |st| st.nickname.as_str());
        let nick = take_chars(nickname.trim(), 24);
        if !nick.is_empty() {
            user.push_str(&format!("【当前约定昵称】：{nick}\n"));
        }
        if let Some(st) = st_opt {
            let skip = st.facts.len().saturating_sub(12);
            if skip < st.facts.len() {
                user.push_str("【已有长期记忆（勿重复记录）】：\n");
                for f in &st.facts[skip..] {
                    user.push_str(&format!("- {}\n", take_chars(f, 120)));
                }
            }
        }

        // 给一个只读的当前心情参考（借用原账本在栈上算衰减，不克隆整棵 MoodState），既让判断有连续体感，也自然用到 now_ms。
        let cur_mood = match st_opt {
            Some(st) => st.decayed_mood(now_ms),
            None => {
                let mut st = MoodState::default();
                st.decay(now_ms);
                st.mood
            }
        };
        user.push_str(&format!(
            "【你当前心情参考】：心情值 {}/100（{}）\n\n",
            cur_mood,
            mood_tone(cur_mood)
        ));

        if user_texts.is_empty() {
            user.push_str("【对方这轮说的话】：\n（无）\n\n");
        } else if user_texts.len() == 1 {
            user.push_str(&format!(
                "【对方这轮说的话】：\n{}\n\n",
                take_chars(&user_texts[0], 800)
            ));
        } else {
            user.push_str("【对方这轮说的话（按发送先后排列）】：\n");
            for (idx, text) in user_texts.iter().enumerate() {
                user.push_str(&format!(
                    "对方本轮第 {} 条：{}\n",
                    idx + 1,
                    take_chars(text, 800)
                ));
            }
            user.push('\n');
        }

        user.push_str(&format!(
            "【你（角色）这一轮实际发出的回复是】（若经过人工审批改字，以这里的最终发出文本为准；判据之一，重点看语气是关心、互怼还是平淡）：\n{}\n\n\
             请按真实先后顺序，把「对方说了什么」和「你实际回了什么」合起来判断心情变化与是否需要记入长期记忆。只输出合法 JSON，不要 markdown 代码块或多余解释。",
            take_chars(reply_text, 800)
        ));

        vec![
            wxlink_ai::llm::ChatMessage::system(system),
            wxlink_ai::llm::ChatMessage::user(user),
        ]
    }

    /// 列出账本里全部条目（含私聊裸 wxid 与 `group:` 群条目），按 key 字典序稳定排序。
    ///
    /// 纯只读：不做衰减、不插入默认项、不写盘。`target` 与账本 key 完全一致
    /// （私聊为 `wxid...`，群条目为 `group:123@chatroom`）。
    pub fn list(&self) -> Vec<MoodEntryView> {
        self.book
            .users
            .iter()
            .map(|(k, st)| entry_view(k, st))
            .collect()
    }

    /// 按 `target` 查单条视图（`target.trim()` 作 key）。
    ///
    /// 若 key 不存在（含 `group:<room>`），基于默认 `MoodState` 返回视图，
    /// **不插入内存 book、不写盘**（修掉旧 `engine.rs` get 也调 `get_mut` 插入默认项的问题）。
    pub fn get(&self, target: &str) -> MoodEntryView {
        let key = target.trim();
        match self.book.users.get(key) {
            Some(st) => entry_view(key, st),
            None => entry_view(key, &MoodState::default()),
        }
    }

    /// 设置 `target` 的专属昵称（去首尾空白、≤24 字；传空串清除昵称）。
    ///
    /// 内存修改成功后立即落盘；落盘失败返回 `Err`（内存已改）。不递增重置代数。
    pub fn set_nickname(&mut self, target: &str, nickname: &str) -> Result<MoodEntryView, String> {
        let key = non_empty_key(target)?;
        self.book.set_nickname(key, nickname);
        self.save()?;
        Ok(self.get(key))
    }

    /// 设置 `target` 的基础心情值（沿用 `MoodBook::set_mood` 的 15..=100 夹取范围）。
    ///
    /// 内存修改成功后立即落盘；落盘失败返回 `Err`（内存已改）。不递增重置代数。
    pub fn set_mood(&mut self, target: &str, mood: i32) -> Result<MoodEntryView, String> {
        let key = non_empty_key(target)?;
        self.book.set_mood(key, mood);
        self.save()?;
        Ok(self.get(key))
    }

    /// 手动给 `target` 追加一条长期记忆（去首尾空白后至少 4 个字符，否则中文 `Err`）。
    ///
    /// 内部走 `MoodState::remember`（去重、≤60 字、最多保留最近 25 条）。
    /// 落盘失败返回 `Err`（内存已改）。不递增重置代数。
    pub fn add_fact(&mut self, target: &str, fact: &str) -> Result<MoodEntryView, String> {
        let key = non_empty_key(target)?;
        let f = fact.trim();
        if f.chars().count() < 4 {
            return Err("长期记忆至少需要 4 个字符".to_string());
        }
        let now = now_ms();
        let st = self.book.get_mut(key);
        st.remember(f);
        st.updated_at = now;
        self.save()?;
        Ok(self.get(key))
    }

    /// 删除 `target` 指定下标的长期记忆；下标越界（或该 key 不存在）返回
    /// `Err("记忆下标 {index} 越界")`，不改动账本也不写盘。
    pub fn remove_fact(&mut self, target: &str, index: usize) -> Result<MoodEntryView, String> {
        let key = non_empty_key(target)?;
        if !self.book.remove_fact(key, index) {
            return Err(format!("记忆下标 {index} 越界"));
        }
        if let Some(st) = self.book.users.get_mut(key) {
            st.updated_at = now_ms();
        }
        self.save()?;
        Ok(self.get(key))
    }

    /// 重置并删除 `target` 的全部心情与记忆，递增重置保护代数并落盘。
    ///
    /// 返回默认状态的视图（`target` 仍是请求的清空目标），但**不会把默认项重新插回
    /// 内存 book**（旧 `bot_mood` 在 reset 后又调 `get_mut` 把空条目插回去，这里修掉）。
    pub fn reset(&mut self, target: &str) -> Result<MoodEntryView, String> {
        let key = non_empty_key(target)?;
        self.book.reset_user(key);
        self.generation += 1;
        self.save()?;
        Ok(self.get(key))
    }
}

/// 单条心情与记忆的展示视图（字段与现有 `Engine::bot_mood` 返回 JSON 对齐，另补 `list` 需要的完整字段）。
///
/// `target` 对私聊是裸 peer wxid，对群条目是与账本 key 一致的 `group:<room>`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MoodEntryView {
    /// 私聊为 peer wxid，群条目为 `group:<room>`（与账本 key 一致）。
    pub target: String,
    /// 总心情值（15~100）。
    pub mood: i32,
    /// 心情数值对应的口语基调（`crate::mood::mood_tone`）。
    pub tone: String,
    /// 约定昵称（可能为空串）。
    pub nickname: String,
    /// 关系阶段描述（`MoodState::intimacy`）。
    pub intimacy: String,
    /// 上一次心情变化原因（过去式短句）。
    pub last_reason: String,
    /// 上次更新时间（毫秒时间戳）。
    pub updated_at: i64,
    /// 七维情绪数值（0~100）。
    pub dims: BTreeMap<String, i32>,
    /// 长期记忆列表。
    pub facts: Vec<String>,
}

/// 从模型**原始返回文本**解析 judge 结果（直接委托 `crate::mood::parse_judge`）。
///
/// # 重要前提
///
/// 传入的 `raw` 必须是模型**未经聊天 `clean_reply` 500 字截断**的原始返回文本！
/// 一旦先过 `clean_reply`，较长的 `reason`/`memory_fact`/`nickname` JSON 会在结尾 `}` 之前被切断，
/// 导致解析失败或悄悄丢掉记忆字段。本函数内部支持模型在 JSON 前后包少量说明文字
/// （`parse_judge` 会自行抠出首个 `{` 到末个 `}` 之间的 JSON 对象）。
pub fn parse_judge_raw(raw: &str) -> Option<JudgeResult> {
    crate::mood::parse_judge(raw)
}

/// 从磁盘读取账本；文件不存在返回默认空账本，其余读取/解析错误返回含路径的中文告警。
fn load_book_from(path: &Path) -> Result<MoodBook, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(MoodBook::default()),
        Err(e) => {
            return Err(format!(
                "读取心情状态文件失败（{}）：{e}；已用空账本启动且未改动原文件，下次保存修改时会覆盖",
                path.display()
            ));
        }
    };
    serde_json::from_str::<MoodBook>(&text).map_err(|e| {
        format!(
            "解析心情状态文件失败（{}）：{e}；已用空账本启动且未改动原文件，下次保存修改时会覆盖",
            path.display()
        )
    })
}

fn entry_view(key: &str, st: &MoodState) -> MoodEntryView {
    MoodEntryView {
        target: key.to_string(),
        mood: st.mood,
        tone: mood_tone(st.mood).to_string(),
        nickname: st.nickname.clone(),
        intimacy: st.intimacy().to_string(),
        last_reason: st.last_reason.clone(),
        updated_at: st.updated_at,
        dims: st.dims.clone(),
        facts: st.facts.clone(),
    }
}

fn non_empty_key(target: &str) -> Result<&str, String> {
    let key = target.trim();
    if key.is_empty() {
        Err("参数 target 不能为空".to_string())
    } else {
        Ok(key)
    }
}

fn take_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::mood::DIMS;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// 每个测试独立的临时路径守卫：Drop 时删除文件、可能的 `.json.tmp` 以及本测试专属目录。
    ///
    /// 绝不读写默认/真实用户的 `bot-state.json`，也绝不删除 `temp_dir()` 本身。
    struct TestPaths {
        root: PathBuf,
        file: PathBuf,
    }

    impl TestPaths {
        fn new(tag: &str) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "wxlink-mood-store-{tag}-{}-{seq}",
                std::process::id()
            ));
            let file = root.join("bot-state.json");
            Self { root, file }
        }

        fn file(&self) -> PathBuf {
            self.file.clone()
        }

        fn tmp_file(&self) -> PathBuf {
            self.file.with_extension("json.tmp")
        }
    }

    impl Drop for TestPaths {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.tmp_file());
            let _ = std::fs::remove_file(&self.file);
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn write_legacy(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn state_json_snapshot(store: &MoodStore, key: &str) -> String {
        serde_json::to_string(store.book().users.get(key).unwrap()).unwrap()
    }

    #[test]
    fn private_scope_reads_legacy_bare_key_and_persists_atomically() {
        let tp = TestPaths::new("legacy");
        let now = now_ms();
        let scope = MemoryScope::private("acc1", "wxid_alice");
        assert_eq!(scope.key(), "wxid_alice", "私聊 key 必须沿用旧裸 wxid");

        // last_decay_at 写当前时间，避免只读视图克隆上衰减把 mood 拉回基线、干扰数值断言。
        write_legacy(
            &tp.file(),
            &format!(
                r#"{{"users":{{"wxid_alice":{{"mood":80,"last_reason":"对方夸了我","last_decay_at":{now},"updated_at":{now},"facts":["在钢厂上班"],"nickname":"阿琳"}}}}}}"#
            ),
        );
        let mut store = MoodStore::open(tp.file());
        assert!(store.load_warning().is_none());
        assert_eq!(store.book().users.get("wxid_alice").unwrap().mood, 80);
        assert_eq!(store.generation(), 0);

        let block = store.state_block_for(&scope, now).expect("私聊总有状态块");
        assert!(block.memories.iter().any(|f| f == "在钢厂上班"));
        assert_eq!(block.nickname, "阿琳");
        assert!(block.mood.contains("80"));

        // 多级不存在的父目录：save 自动建目录并原子替换。
        let deep_file = tp
            .root
            .join("lvl1")
            .join("lvl2")
            .join("lvl3")
            .join("bot-state.json");
        let mut deep_store = MoodStore::open(&deep_file);
        assert!(!deep_file.exists(), "open 不存在的路径不应顺手创建文件");
        deep_store.set_nickname("wxid_alice", "阿琳").unwrap();
        deep_store.add_fact("wxid_alice", "在钢厂上班").unwrap();
        deep_store.set_mood("wxid_alice", 85).unwrap();
        deep_store.save().unwrap();

        let reopened = MoodStore::open(&deep_file);
        assert!(reopened.load_warning().is_none());
        let st = reopened.book().users.get("wxid_alice").unwrap();
        assert_eq!(st.mood, 85);
        assert_eq!(st.nickname, "阿琳");
        assert!(st.facts.iter().any(|f| f == "在钢厂上班"));
        assert!(!deep_store.path().with_extension("json.tmp").exists());

        // 原 legacy 路径也经写操作保存一次，确认重开一致且目录无 .tmp 残留。
        store.set_mood("wxid_alice", 66).unwrap();
        assert_eq!(MoodStore::open(tp.file()).get("wxid_alice").mood, 66);
        for dir in [tp.root.clone(), deep_file.parent().unwrap().to_path_buf()] {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let p = entry.unwrap().path();
                assert!(
                    !p.extension().is_some_and(|ext| ext == "tmp"),
                    "目录里残留 .tmp 文件: {}",
                    p.display()
                );
            }
        }
        assert!(!tp.tmp_file().exists());
    }

    #[test]
    fn group_scope_never_leaks_private_facts_or_nickname() {
        let tp = TestPaths::new("group-isolation");
        let mut store = MoodStore::open(tp.file());
        store.add_fact("wxid_alice", "有高血压").unwrap();
        store.set_nickname("wxid_alice", "宝贝").unwrap();

        let group = MemoryScope::group("acc1", " 123@chatroom ");
        assert_eq!(group.key(), "group:123@chatroom", "群 room 首尾空白应去掉");

        // 群 key 尚不存在 -> None，绝不回落去查发言人私聊。
        assert!(store.state_block_for(&group, now_ms()).is_none());
        let (g_facts, g_nick) = store.facts_and_nickname(&group);
        assert!(g_facts.is_empty() && g_nick.is_empty());

        // 即使 room 字符串恰好等于私聊 wxid，也必须查 group:wxid_alice 而非裸 wxid_alice。
        let tricky_group = MemoryScope::group("acc1", "wxid_alice");
        assert!(store.state_block_for(&tricky_group, now_ms()).is_none());

        // 给群 key 写群自己的记忆与昵称。
        let group_judge = JudgeResult {
            mood_delta: 2,
            dims: BTreeMap::from([("happy".to_string(), 2)]),
            reason: "群里约周末爬山，我当时挺期待".into(),
            memory_fact: "群里约周五爬山".into(),
            nickname: "爬山小分队".into(),
        };
        let now = now_ms();
        assert!(store
            .apply_judged(&group, &group_judge, now, Some(store.generation()))
            .unwrap());

        let before_len = store.book().users.len();
        for _ in 0..5 {
            let block = store
                .state_block_for(&group, now_ms())
                .expect("群 key 已存在应返回群状态块");
            assert!(block.memories.iter().any(|f| f == "群里约周五爬山"));
            assert!(block.memories.iter().all(|f| !f.contains("高血压")));
            assert_eq!(block.nickname, "爬山小分队");
            assert!(!block.mood.contains("宝贝") && !block.mood.contains("高血压"));
            assert!(store
                .facts_and_nickname(&group)
                .0
                .contains(&"群里约周五爬山".to_string()));
        }
        assert_eq!(store.book().users.len(), before_len);
        assert_eq!(
            before_len, 2,
            "账本里只应有私聊 wxid_alice 和群 group:123@chatroom 两条"
        );

        // 私聊原条目完全没被群 judge 污染。
        let alice = store.book().users.get("wxid_alice").unwrap();
        assert_eq!(alice.nickname, "宝贝");
        assert_eq!(alice.facts, vec!["有高血压".to_string()]);
        assert!(!alice.facts.iter().any(|f| f.contains("爬山")));
    }

    #[test]
    fn readonly_peek_and_default_get_do_not_mutate_book_or_disk() {
        let tp = TestPaths::new("readonly");
        let mut store = MoodStore::open(tp.file());
        assert!(store.book().users.is_empty());
        assert!(!tp.file().exists());

        // 不存在的私聊 peer：返回默认视图/状态块，但内存和磁盘都不新增东西。
        let scope_new = MemoryScope::private("acc1", "wxid_new");
        assert!(store.state_block_for(&scope_new, now_ms()).is_some());
        assert_eq!(
            store.facts_and_nickname(&scope_new),
            (Vec::new(), String::new())
        );
        let v = store.get("  wxid_new  ");
        assert_eq!(v.target, "wxid_new");
        assert_eq!(v.mood, MoodState::default().mood);
        assert!(v.facts.is_empty());
        assert!(store.book().users.is_empty());
        assert!(!tp.file().exists(), "纯只读方法绝不能顺手建文件");

        // 已存在且 last_decay_at 在 6 小时前的条目：只读接口不得在 book 内做原地衰减。
        let old_decay = now_ms() - 6 * 3_600_000;
        write_legacy(
            &tp.file(),
            &format!(
                r#"{{"users":{{"wxid_old":{{"mood":50,"last_reason":"有点累","last_decay_at":{old_decay},"updated_at":{old_decay},"facts":["喜欢爬山"],"nickname":"阿旧"}}}}}}"#
            ),
        );
        store = MoodStore::open(tp.file());
        let disk_before = std::fs::read_to_string(tp.file()).unwrap();
        let snap_before = state_json_snapshot(&store, "wxid_old");
        let mood_before = store.book().users.get("wxid_old").unwrap().mood;
        let decay_at_before = store.book().users.get("wxid_old").unwrap().last_decay_at;

        let scope_old = MemoryScope::private("acc1", "wxid_old");
        let _ = store.state_block_for(&scope_old, now_ms());
        let _ = store.facts_and_nickname(&scope_old);
        let _ = store.get("wxid_old");
        let _ = store.list();
        let _ = store.judge_messages(
            &scope_old,
            "小助手",
            "阿旧",
            &["今天好累".to_string()],
            "注意休息",
            now_ms(),
        );

        let snap_after = state_json_snapshot(&store, "wxid_old");
        assert_eq!(
            snap_before, snap_after,
            "只读接口不得改 book 内任何字段（含 last_decay_at/mood）"
        );
        assert_eq!(
            store.book().users.get("wxid_old").unwrap().mood,
            mood_before
        );
        assert_eq!(
            store.book().users.get("wxid_old").unwrap().last_decay_at,
            decay_at_before
        );
        assert_eq!(std::fs::read_to_string(tp.file()).unwrap(), disk_before);
        assert_eq!(store.book().users.len(), 1);
    }

    #[test]
    fn manual_edits_bump_generation_and_stale_judge_is_discarded() {
        let tp = TestPaths::new("generation");
        let mut store = MoodStore::open(tp.file());
        let scope = MemoryScope::private("acc1", "wxid_alice");

        let g0 = store.generation();
        assert_eq!(g0, 0);

        // reset 前先有内容，再 reset 落盘，记下 reset 后的磁盘字节作为基准。
        store.add_fact("wxid_alice", "喜欢吃辣的面条").unwrap();
        let reset_view = store.reset("wxid_alice").unwrap();
        assert!(reset_view.facts.is_empty());
        assert!(store.generation() > g0, "reset 必须递增重置保护代数");
        let gen_after_reset = store.generation();
        let disk_after_reset = std::fs::read_to_string(tp.file()).unwrap();

        let stale = JudgeResult {
            mood_delta: -5,
            reason: "旧任务回来的过时判断".into(),
            memory_fact: "过期的病史记忆不应回写".into(),
            nickname: "旧昵称".into(),
            ..Default::default()
        };
        let stale_ret = store
            .apply_judged(&scope, &stale, now_ms(), Some(g0))
            .expect("代数不匹配不是 IO 错误，应返回 Ok(false)");
        assert!(!stale_ret);
        assert!(
            !store.book().users.contains_key("wxid_alice"),
            "旧任务不得写回内存"
        );
        assert_eq!(
            std::fs::read_to_string(tp.file()).unwrap(),
            disk_after_reset,
            "旧任务被拒绝时磁盘文件必须一字节不动"
        );
        assert!(!tp.tmp_file().exists());
        let reread = MoodStore::open(tp.file());
        assert!(!reread.book().users.contains_key("wxid_alice"));

        // 用当前最新代数 -> 正常应用并落盘。
        let fresh = JudgeResult {
            mood_delta: 3,
            dims: BTreeMap::from([("happy".to_string(), 3)]),
            reason: "对方说周末不加班了，我当时挺替她高兴".into(),
            memory_fact: "对方周末喜欢去爬山".into(),
            nickname: "阿哲".into(),
        };
        assert!(store
            .apply_judged(&scope, &fresh, now_ms(), Some(store.generation()))
            .unwrap());
        let reloaded = MoodStore::open(tp.file());
        let st = reloaded.book().users.get("wxid_alice").unwrap();
        assert!(st.facts.contains(&"对方周末喜欢去爬山".to_string()));
        assert_eq!(st.nickname, "阿哲");
        assert_eq!(st.mood, MoodState::default().mood + 3);

        // 连续两轮不带代数的顺序 apply_judged(None) 都生效不被误丢。
        let round2 = JudgeResult {
            mood_delta: 2,
            memory_fact: "对方最近在备考证书考试".into(),
            ..Default::default()
        };
        assert!(store.apply_judged(&scope, &round2, now_ms(), None).unwrap());
        let mood_after_round1 = store.get("wxid_alice").mood;
        assert!(store.apply_judged(&scope, &round2, now_ms(), None).unwrap());
        let st2 = store.get("wxid_alice");
        assert_eq!(
            st2.facts.len(),
            2,
            "第二轮重复 fact 应被 remember 去重但心情仍叠加"
        );
        assert_eq!(st2.mood, mood_after_round1 + 2);

        // reload 也属于重置代数变化点，并让排队旧任务失效。
        let g_before_reload = store.generation();
        store.reload().unwrap();
        assert!(
            store.generation() > g_before_reload,
            "成功 reload 应递增代数"
        );
        assert_eq!(gen_after_reset + 1, store.generation());
        assert!(!store
            .apply_judged(&scope, &stale, now_ms(), Some(g_before_reload))
            .unwrap());
    }

    #[test]
    fn judge_prompt_uses_persona_and_never_hardcodes_whale_or_food() {
        let tp = TestPaths::new("prompt");
        let mut store = MoodStore::open(tp.file());
        store.add_fact("wxid_alice", "对青霉素过敏").unwrap();
        store.set_nickname("wxid_alice", "阿哲").unwrap();

        let private_scope = MemoryScope::private("acc1", "wxid_alice");
        let group_scope = MemoryScope::group("acc1", "123@chatroom");
        let long_input = "长".repeat(900);
        let user_texts = vec![long_input.clone(), "第二句：叫我阿哲就好".to_string()];
        let dims_keys = [
            "happy",
            "calm",
            "sweet",
            "heartache",
            "worry",
            "sad",
            "jealous",
        ];
        let forbidden = [
            "大肥鱼",
            "大白饭",
            "赛博伴侣",
            "偷吃 token",
            "偷吃token",
            "胖鱼",
            "流线型身材",
        ];

        let msgs = store.judge_messages(
            &private_scope,
            "小助手",
            "群友阿哲",
            &user_texts,
            "好的，记得避开青霉素",
            now_ms(),
        );
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, "system");
        assert_eq!(msgs[1].role, "user");
        let sys = &msgs[0].content;
        let usr = &msgs[1].content;
        assert!(sys.contains("你是「小助手」"), "{sys}");
        for w in forbidden {
            assert!(!sys.contains(w), "system 不应含硬编码词 {w}: {sys}");
            assert!(!usr.contains(w), "user 不应含硬编码词 {w}: {usr}");
        }
        for field in ["moodDelta", "memory_fact", "nickname"] {
            assert!(sys.contains(field), "system 缺字段名 {field}");
        }
        for k in dims_keys {
            assert!(sys.contains(&format!("\"{k}\"")), "system 缺 dims 键 {k}");
        }
        assert!(sys.contains("不要把角色自己的人设喜好与口头习惯"), "{sys}");
        assert!(sys.contains("一对一私聊场景"));
        assert!(usr.contains("【本轮发言人】：群友阿哲"));
        assert!(usr.contains("【当前约定昵称】：阿哲"));
        assert!(usr.contains("对青霉素过敏"));
        assert!(usr.contains("对方本轮第 1 条"));
        assert!(usr.contains("对方本轮第 2 条"));
        assert!(
            !usr.contains(&long_input),
            "每条用户发言应截断到 800 字，不能整段 900 字塞入"
        );
        assert!(usr.contains("你（角色）这一轮实际发出的回复是"));

        // 空 persona_name -> 通用助手称谓，不能含「赛博伴侣」或空角色括号。
        let default_msgs = store.judge_messages(
            &private_scope,
            "   ",
            "",
            &["今天加班".to_string()],
            "辛苦了",
            now_ms(),
        );
        let def_sys = &default_msgs[0].content;
        assert!(def_sys.contains("你是用户的微信 AI 助手"));
        assert!(!def_sys.contains("你是「」"));
        for w in forbidden {
            assert!(!def_sys.contains(w), "默认 system 不应含硬编码词 {w}");
        }

        // Group scope：带防张冠李戴说明，且不混私聊记忆进 user。
        let group_msgs = store.judge_messages(
            &group_scope,
            "小助手",
            "发言人甲",
            &["周五去爬山吗".to_string()],
            "看大家时间",
            now_ms(),
        );
        let g_sys = &group_msgs[0].content;
        let g_usr = &group_msgs[1].content;
        assert!(
            g_sys.contains("群聊") && g_sys.contains("张冠李戴"),
            "{g_sys}"
        );
        assert!(
            g_sys.contains("不要把角色自己的人设喜好与口头习惯"),
            "{g_sys}"
        );
        assert!(
            !g_usr.contains("对青霉素过敏"),
            "群 judge 上下文不得带私聊 facts"
        );
        assert!(!g_usr.contains("阿哲"), "群 judge 上下文不得带私聊约定昵称");
        for w in forbidden {
            assert!(!g_sys.contains(w));
        }
    }

    #[test]
    fn parse_judge_raw_handles_long_untruncated_json_and_existing_facts_merge() {
        let tp = TestPaths::new("parse-raw");
        let mut store = MoodStore::open(tp.file());
        store.add_fact("wxid_alice", "对方住在城南老城区").unwrap();

        let long_reason =
            "对方说自己青霉素过敏且最近连续熬夜加班身体不舒服，我当时又心疼又担心她的身体"
                .repeat(10);
        let long_fact = "对方对青霉素严重过敏，曾在医院输液时出现皮疹，以后买感冒药或消炎药前都要先提醒她核对成分".repeat(3);
        assert!(long_reason.chars().count() > 300);
        assert!(long_fact.chars().count() > 100);
        // 手工按顺序拼 JSON，让 reason 把 memory_fact / nickname / 结尾 } 推到 500 字之后。
        let raw = format!(
            "好的，结果如下：\n{{\"moodDelta\":-4,\"dims\":{{\"happy\":0,\"calm\":0,\"sweet\":0,\"heartache\":5,\"worry\":4,\"sad\":1,\"jealous\":0}},\"reason\":\"{long_reason}\",\"confidence\":90,\"memory_fact\":\"{long_fact}\",\"nickname\":\"阿哲\"}}\n以上。"
        );
        assert!(raw.chars().count() > 600, "测试 JSON 本身必须超过 600 字符");

        // 1) 过聊天 clean_reply 500 字截断后，JSON 被切断或关键字段丢失。
        let cleaned = wxlink_ai::llm::clean_reply(&raw);
        assert!(cleaned.chars().count() <= 501);
        let parsed_after_clean = crate::mood::parse_judge(&cleaned);
        let lost_by_clean = match &parsed_after_clean {
            None => true,
            Some(r) => r.memory_fact.is_empty() || r.nickname != "阿哲",
        };
        assert!(
            lost_by_clean,
            "预期 clean_reply(500) 会破坏长 JSON 的记忆/昵称字段: {parsed_after_clean:?}"
        );

        // 2) 原始未截断文本用 parse_judge_raw 完整解析（含前后多余文字）。
        let parsed = parse_judge_raw(&raw).expect("未截断原始 JSON 必须能解析");
        assert_eq!(parsed.mood_delta, -4);
        assert_eq!(parsed.reason, long_reason);
        assert_eq!(parsed.memory_fact, long_fact);
        assert_eq!(parsed.nickname, "阿哲");
        assert_eq!(parsed.dims.get("heartache"), Some(&5));
        assert_eq!(parsed.dims.get("worry"), Some(&4));

        // 3) 应用到 Private scope：与已有 facts 合并、remember 截 60 字去重、mood 按 apply 变化并落盘。
        let scope = MemoryScope::private("acc1", "wxid_alice");
        let before_mood = store.get("wxid_alice").mood;
        let base_dims_happy = store
            .get("wxid_alice")
            .dims
            .get("heartache")
            .copied()
            .unwrap_or(0);
        assert!(store
            .apply_judged(&scope, &parsed, now_ms(), Some(store.generation()))
            .unwrap());

        let expected_fact_prefix: String = long_fact.chars().take(60).collect();
        let reloaded = MoodStore::open(tp.file());
        let st = reloaded.book().users.get("wxid_alice").unwrap();
        assert_eq!(st.mood, (before_mood - 4).clamp(15, 100));
        assert_eq!(st.nickname, "阿哲");
        assert!(
            st.facts.contains(&"对方住在城南老城区".to_string()),
            "旧 facts 不能被冲掉"
        );
        assert_eq!(
            st.facts
                .iter()
                .filter(|f| *f == &expected_fact_prefix)
                .count(),
            1
        );
        assert_eq!(
            st.dims.get("heartache").copied(),
            Some((base_dims_happy + 5).min(100))
        );

        // 再应用一次相同结果：记忆不重复（remember 去重），心情继续按 apply 规则变化。
        assert!(store.apply_judged(&scope, &parsed, now_ms(), None).unwrap());
        let st2 = MoodStore::open(tp.file())
            .book()
            .users
            .get("wxid_alice")
            .cloned()
            .unwrap();
        assert_eq!(
            st2.facts
                .iter()
                .filter(|f| *f == &expected_fact_prefix)
                .count(),
            1,
            "重复 judge 结果不能写出重复记忆"
        );
        assert!(st2.facts.contains(&"对方住在城南老城区".to_string()));
    }

    #[test]
    fn manual_validation_and_views_match_bot_mood_contract() {
        let tp = TestPaths::new("manual");
        let mut store = MoodStore::open(tp.file());

        // 少于 4 字符（含纯空白）报中文 Err，且失败校验不插入默认用户、不写盘。
        let err_short = store.add_fact("wxid_a", "三个字").unwrap_err();
        assert!(err_short.contains("4 个字符"), "{err_short}");
        assert!(store.add_fact("wxid_a", "   ").is_err());
        assert!(store.add_fact("   ", "这是一条够长的记忆").is_err());
        assert!(store.book().users.is_empty());
        assert!(!tp.file().exists());

        // remove_fact 越界中文报错且不产生默认项。
        assert_eq!(
            store.remove_fact("wxid_a", 0).unwrap_err(),
            "记忆下标 0 越界".to_string()
        );
        assert!(store.book().users.is_empty());

        // set_mood 夹取 15..=100。
        assert_eq!(store.set_mood("wxid_a", 5).unwrap().mood, 15);
        assert_eq!(store.set_mood("wxid_a", 120).unwrap().mood, 100);
        let v60 = store.set_mood("wxid_a", 60).unwrap();
        assert_eq!(v60.mood, 60);
        assert_eq!(v60.tone, mood_tone(60));
        assert!(!v60.intimacy.is_empty());
        assert_eq!(v60.dims.len(), 7, "视图 dims 与 MoodState 七维一致");
        assert_eq!(v60.last_reason, store.get("wxid_a").last_reason);
        assert!(v60.updated_at > 0);

        // 视图字段与 bot_mood 契约一致：tone / intimacy / dims / facts。
        store.set_nickname("wxid_a", "  阿哲  ").unwrap();
        let long_nick = "一二三四五六七八九十甲乙丙丁戊己庚辛壬癸子丑寅卯辰巳午未申酉戌亥";
        let vn = store.set_nickname("wxid_a", long_nick).unwrap();
        assert_eq!(vn.nickname.chars().count(), 24, "昵称最多 24 字");
        assert_eq!(store.set_nickname("wxid_a", "").unwrap().nickname, "");

        store.add_fact("wxid_a", "在钢厂上班").unwrap();
        store.add_fact("wxid_a", "喜欢下雨天").unwrap();
        let v = store.get("wxid_a");
        assert_eq!(v.tone, mood_tone(v.mood));
        assert_eq!(v.intimacy, store.book().users["wxid_a"].intimacy());
        assert_eq!(
            v.facts,
            vec!["在钢厂上班".to_string(), "喜欢下雨天".to_string()]
        );

        assert_eq!(
            store.remove_fact("wxid_a", 9).unwrap_err(),
            "记忆下标 9 越界".to_string()
        );
        let after_rm = store.remove_fact("wxid_a", 0).unwrap();
        assert_eq!(after_rm.facts, vec!["喜欢下雨天".to_string()]);

        // 群条目（group: 开头 key）也统一走 target 规则并出现在 list 里。
        store.set_mood("group:99@chatroom", 75).unwrap();
        let list = store.list();
        assert_eq!(list.len(), 2);
        assert_eq!(
            list[0].target, "group:99@chatroom",
            "BTreeMap 按字典序稳定排序"
        );
        assert_eq!(list[1].target, "wxid_a");

        // 写操作确实落盘（重开 store 一致）。
        let from_disk = MoodStore::open(tp.file());
        assert_eq!(from_disk.list(), list);

        // reset 后内存与磁盘都不再有该 key，get 返回默认视图且不再插回 book。
        let before_reset_gen = store.generation();
        let reset_view = store.reset("wxid_a").unwrap();
        assert_eq!(reset_view.target, "wxid_a");
        assert_eq!(reset_view.mood, MoodState::default().mood);
        assert!(reset_view.facts.is_empty());
        assert_eq!(store.generation(), before_reset_gen + 1);
        assert!(!store.book().users.contains_key("wxid_a"));
        let after_get = store.get("wxid_a");
        assert_eq!(after_get.mood, MoodState::default().mood);
        assert!(!store.book().users.contains_key("wxid_a"));
        assert!(!MoodStore::open(tp.file())
            .book()
            .users
            .contains_key("wxid_a"));
        assert_eq!(
            store.list().len(),
            1,
            "reset 后 list 只剩群条目，不残留被重置私聊空壳"
        );
    }

    #[test]
    fn open_corrupt_or_unreadable_sets_warning_without_overwriting_and_reload_recovers() {
        let tp = TestPaths::new("corrupt");
        let corrupt = "{\"users\":{broken json";
        write_legacy(&tp.file(), corrupt);

        let store = MoodStore::open(tp.file());
        let warn = store.load_warning().expect("解析失败必须有 load_warning");
        assert!(warn.contains("解析") || warn.contains("读取"));
        assert!(
            warn.contains(&tp.file().display().to_string()),
            "告警需含路径: {warn}"
        );
        assert!(store.book().users.is_empty());
        assert_eq!(
            std::fs::read_to_string(tp.file()).unwrap(),
            corrupt,
            "open 绝不能覆盖损坏原文件"
        );

        // save 失败也显式返回中文 Err：把目标路径指到一个目录上，rename 必失败。
        let dir_target = tp.root.join("i-am-a-directory");
        std::fs::create_dir_all(&dir_target).unwrap();
        let bad_store = MoodStore::open(&dir_target);
        let save_err = bad_store.save().unwrap_err();
        assert!(!save_err.is_empty(), "落盘失败必须返回非空中文 Err");

        // 外部修复文件后 reload：替换内存 book、清 warning、递增 generation；再坏一次 reload 保留内存。
        let mut store = store;
        let g0 = store.generation();
        write_legacy(&tp.file(), "{\"users\":{\"wxid_ok\":{\"mood\":77}}}");
        store.reload().unwrap();
        assert!(store.load_warning().is_none());
        assert_eq!(store.generation(), g0 + 1);
        assert_eq!(store.book().users["wxid_ok"].mood, 77);

        write_legacy(&tp.file(), "not-json-at-all");
        assert!(store.reload().is_err());
        assert_eq!(store.generation(), g0 + 1, "失败的 reload 不应递增代数");
        assert_eq!(
            store.book().users["wxid_ok"].mood,
            77,
            "失败的 reload 不应清空内存好数据"
        );
    }

    fn ref_decayed_snapshot(store: &MoodStore, key: &str, now_ms: i64) -> MoodState {
        let mut st = store.book().users.get(key).cloned().unwrap_or_default();
        st.decay(now_ms);
        st
    }

    /// 优化前 `state_block_for` 的参考实现：局部克隆 `MoodState` 后 `decay` 再取字段。
    fn ref_state_block_for(
        store: &MoodStore,
        scope: &MemoryScope,
        now_ms: i64,
    ) -> Option<StateBlock> {
        match scope {
            MemoryScope::Private { .. } => {
                let st = ref_decayed_snapshot(store, &scope.key(), now_ms);
                Some(StateBlock {
                    mood: st.render(),
                    memories: st.facts.clone(),
                    intimacy: st.intimacy().to_string(),
                    nickname: st.nickname.clone(),
                })
            }
            MemoryScope::Group { .. } => {
                let st_ref = store.book().users.get(&scope.key())?;
                let mut st = st_ref.clone();
                st.decay(now_ms);
                Some(StateBlock {
                    mood: st.render(),
                    memories: st.facts.clone(),
                    intimacy: st.intimacy().to_string(),
                    nickname: st.nickname.clone(),
                })
            }
        }
    }

    /// 优化前 `judge_messages` 的参考实现（`facts_and_nickname` 全量克隆 + 克隆快照衰减）。
    fn ref_judge_messages(
        store: &MoodStore,
        scope: &MemoryScope,
        persona_name: &str,
        speaker_label: &str,
        user_texts: &[String],
        reply_text: &str,
        now_ms: i64,
    ) -> Vec<wxlink_ai::llm::ChatMessage> {
        let role_trim = persona_name.trim();
        let role_head = take_chars(role_trim, 40);
        let role_line = if role_head.is_empty() {
            "你是用户的微信 AI 助手".to_string()
        } else {
            format!("你是「{role_head}」")
        };

        let scope_rule = match scope {
            MemoryScope::Group { .. } => {
                "场景说明：这是多人群聊场景。memory_fact 只记录明确属于本轮发言人或本群共同约定的事实，\
                 严禁张冠李戴到别的群友身上，也不要写入群外私聊信息；涉及具体群友的事实用第三人称写明是谁。\n"
            }
            MemoryScope::Private { .. } => {
                "场景说明：这是一对一私聊场景。memory_fact 记录关于对方本人的长期稳定事实或双方约定。\n"
            }
        };

        let system = format!(
            "{role_line}，你正在评估这个角色刚经历一轮微信对话后的心情与长期记忆变化。\n\n{JUDGE_SYSTEM}\n\n{scope_rule}"
        );

        let mut user = String::new();
        let label = take_chars(speaker_label.trim(), 64);
        if !label.is_empty() {
            user.push_str(&format!("【本轮发言人】：{label}\n"));
        }

        let (facts, nickname) = store.facts_and_nickname(scope);
        let nick = take_chars(nickname.trim(), 24);
        if !nick.is_empty() {
            user.push_str(&format!("【当前约定昵称】：{nick}\n"));
        }
        if !facts.is_empty() {
            user.push_str("【已有长期记忆（勿重复记录）】：\n");
            let skip = facts.len().saturating_sub(12);
            for f in facts.iter().skip(skip) {
                user.push_str(&format!("- {}\n", take_chars(f, 120)));
            }
        }

        let cur = ref_decayed_snapshot(store, &scope.key(), now_ms);
        user.push_str(&format!(
            "【你当前心情参考】：心情值 {}/100（{}）\n\n",
            cur.mood,
            mood_tone(cur.mood)
        ));

        if user_texts.is_empty() {
            user.push_str("【对方这轮说的话】：\n（无）\n\n");
        } else if user_texts.len() == 1 {
            user.push_str(&format!(
                "【对方这轮说的话】：\n{}\n\n",
                take_chars(&user_texts[0], 800)
            ));
        } else {
            user.push_str("【对方这轮说的话（按发送先后排列）】：\n");
            for (idx, text) in user_texts.iter().enumerate() {
                user.push_str(&format!(
                    "对方本轮第 {} 条：{}\n",
                    idx + 1,
                    take_chars(text, 800)
                ));
            }
            user.push('\n');
        }

        user.push_str(&format!(
            "【你（角色）这一轮实际发出的回复是】（若经过人工审批改字，以这里的最终发出文本为准；判据之一，重点看语气是关心、互怼还是平淡）：\n{}\n\n\
             请按真实先后顺序，把「对方说了什么」和「你实际回了什么」合起来判断心情变化与是否需要记入长期记忆。只输出合法 JSON，不要 markdown 代码块或多余解释。",
            take_chars(reply_text, 800)
        ));

        vec![
            wxlink_ai::llm::ChatMessage::system(system),
            wxlink_ai::llm::ChatMessage::user(user),
        ]
    }

    fn assert_state_block_opt_eq(
        actual: Option<StateBlock>,
        expected: Option<StateBlock>,
        ctx: &str,
    ) {
        match (actual, expected) {
            (Some(a), Some(e)) => {
                assert_eq!(a.mood, e.mood, "{ctx}: mood 段落不一致");
                assert_eq!(a.memories, e.memories, "{ctx}: memories 不一致");
                assert_eq!(a.intimacy, e.intimacy, "{ctx}: intimacy 不一致");
                assert_eq!(a.nickname, e.nickname, "{ctx}: nickname 不一致");
            }
            (None, None) => {}
            (a, e) => panic!(
                "{ctx}: Some/None 不一致（actual_some={}, expected_some={}）",
                a.is_some(),
                e.is_some()
            ),
        }
    }

    fn assert_chat_messages_eq(
        actual: &[wxlink_ai::llm::ChatMessage],
        expected: &[wxlink_ai::llm::ChatMessage],
        ctx: &str,
    ) {
        assert_eq!(actual.len(), expected.len(), "{ctx}: 消息条数不一致");
        for (i, (a, e)) in actual.iter().zip(expected.iter()).enumerate() {
            assert_eq!(a.role, e.role, "{ctx}: 第 {i} 条 role 不一致");
            assert_eq!(a.content, e.content, "{ctx}: 第 {i} 条 content 不一致");
            assert_eq!(a.images, e.images, "{ctx}: 第 {i} 条 images 不一致");
        }
    }

    fn sample_mood_state(
        seed: usize,
        facts_len: usize,
        dim_mode: usize,
        now_base: i64,
    ) -> MoodState {
        let mut dims = BTreeMap::new();
        match dim_mode % 4 {
            0 => {} // 维度全缺键
            1 => {
                for (idx, (k, _)) in DIMS.iter().enumerate() {
                    dims.insert((*k).to_string(), ((seed + idx * 7) % 95) as i32);
                }
            }
            2 => {
                dims.insert("happy".to_string(), 12);
                dims.insert("sad".to_string(), 11);
                dims.insert("worry".to_string(), 30);
            }
            _ => {
                for (k, _) in DIMS {
                    dims.insert((*k).to_string(), 0);
                }
                dims.insert("额外未知键".to_string(), 88);
            }
        }
        let decay_ago = match seed % 5 {
            0 => 0_i64,
            1 => 30_000,
            2 => 2 * 3_600_000,
            3 => 11 * 3_600_000,
            _ => 40 * 3_600_000,
        };
        let update_offsets = [
            10 * 60_000,
            5 * 3_600_000 + 123_456,
            30 * 3_600_000 + 234_567,
            80 * 3_600_000 + 345_678,
        ];
        let updated_at = now_base - update_offsets[seed % update_offsets.len()];
        let last_decay_at = now_base - decay_ago;
        let moods = [20, 45, 60, 72, 81, 82, 88, 95];
        let reasons = ["", "  ", "对方说今天很累，我有点担心", "  一起聊到深夜  "];
        let nicknames = [
            "",
            "阿哲",
            "  阿哲  ",
            "一二三四五六七八九十甲乙丙丁戊己庚辛壬癸子丑寅卯辰巳午未申酉戌亥",
        ];
        let facts = (0..facts_len)
            .map(|j| format!("第{j}条关于对方的长期事实 seed={seed}"))
            .collect();
        MoodState {
            mood: moods[seed % moods.len()],
            dims,
            last_reason: reasons[seed % reasons.len()].to_string(),
            updated_at,
            last_decay_at,
            facts,
            nickname: nicknames[seed % nicknames.len()].to_string(),
        }
    }

    #[test]
    fn state_block_for_borrowed_matches_reference_matrix() {
        let tp = TestPaths::new("borrowed-block-matrix");
        let mut store = MoodStore::open(tp.file());
        assert!(store.book().users.is_empty());
        let now_base = now_ms();
        let facts_lens = [0usize, 3, 8, 25, 50];

        for i in 0..30 {
            let scope = if i % 2 == 0 {
                MemoryScope::private("acc1", format!("wxid_user_{i}"))
            } else {
                MemoryScope::group("acc1", format!("room_{i}@chatroom"))
            };
            let st = sample_mood_state(i, facts_lens[i % facts_lens.len()], i, now_base);
            // 交叉放置裸 room / group:peer 干扰键，确认 key 查询与借用路径严格按 scope.key() 取值。
            let decoy_key = match &scope {
                MemoryScope::Group { room, .. } => room.clone(),
                MemoryScope::Private { peer, .. } => format!("group:{peer}"),
            };

            store.book.users.remove(&scope.key());
            let book_before_missing = serde_json::to_string(store.book()).unwrap();
            for now_param in [now_base, now_base - 45_000, now_base + 30_000] {
                let expected = ref_state_block_for(&store, &scope, now_param);
                let actual = store.state_block_for(&scope, now_param);
                assert_state_block_opt_eq(actual, expected, "key 缺失分支");
            }
            assert_eq!(
                serde_json::to_string(store.book()).unwrap(),
                book_before_missing
            );
            assert_eq!(
                store.facts_and_nickname(&scope),
                (Vec::<String>::new(), String::new())
            );

            store.book.users.insert(scope.key(), st.clone());
            store
                .book
                .users
                .entry(decoy_key)
                .or_insert_with(|| sample_mood_state(i + 100, 2, 1, now_base));
            let users_len = store.book.users.len();
            let book_before = serde_json::to_string(store.book()).unwrap();
            for now_param in [
                now_base,
                now_base - 45_000,
                now_base - 59_999,
                now_base + 30_000,
                now_base - 3_600_000,
            ] {
                let expected = ref_state_block_for(&store, &scope, now_param);
                let actual = store.state_block_for(&scope, now_param);
                assert_state_block_opt_eq(actual, expected, "key 存在分支");
            }
            assert_eq!(
                serde_json::to_string(store.book()).unwrap(),
                book_before,
                "state_block_for 前后序列化 self.book 必须逐字节不变"
            );
            assert_eq!(store.book().users.len(), users_len);
            assert_eq!(
                store.facts_and_nickname(&scope),
                (st.facts.clone(), st.nickname.clone()),
                "facts_and_nickname 公开签名与完整 facts 返回值保持兼容"
            );
        }
        assert!(!tp.file().exists(), "纯内存只读测试不得创建账本文件");
    }

    #[test]
    fn judge_messages_borrowed_matches_reference_matrix() {
        let tp = TestPaths::new("judge-borrowed-matrix");
        let mut store = MoodStore::open(tp.file());
        let now_base = now_ms();
        let facts_lens = [0usize, 1, 11, 12, 13, 25, 50];
        let long_name = "一二三四五六七八九十".repeat(5);
        let long_reply = "回".repeat(900);
        let long_input = "长".repeat(900);

        for (idx, &flen) in facts_lens.iter().enumerate() {
            let private_scope = MemoryScope::private("acc1", format!("wxid_judge_{idx}"));
            let group_scope = MemoryScope::group("acc1", format!("judge_room_{idx}@chatroom"));
            let st = sample_mood_state(idx + 3, flen, idx % 4, now_base);

            for scope in [&private_scope, &group_scope] {
                store.book.users.remove(&scope.key());
                let cases: [(&str, &str, Vec<String>, &str); 3] = [
                    (
                        "小助手",
                        "群友阿哲",
                        vec!["今天加班到十点".to_string()],
                        "辛苦了，早点休息",
                    ),
                    ("   ", "", Vec::new(), ""),
                    (
                        long_name.as_str(),
                        long_name.as_str(),
                        vec![
                            long_input.clone(),
                            "第二句".to_string(),
                            "第三句".to_string(),
                        ],
                        long_reply.as_str(),
                    ),
                ];

                let book_before_missing = serde_json::to_string(store.book()).unwrap();
                for case in &cases {
                    let (persona, speaker, user_texts, reply) = case;
                    let expected = ref_judge_messages(
                        &store, scope, persona, speaker, user_texts, reply, now_base,
                    );
                    let actual =
                        store.judge_messages(scope, persona, speaker, user_texts, reply, now_base);
                    assert_chat_messages_eq(&actual, &expected, "judge_messages key 缺失");
                }
                assert_eq!(
                    serde_json::to_string(store.book()).unwrap(),
                    book_before_missing
                );

                store.book.users.insert(scope.key(), st.clone());
                let book_before = serde_json::to_string(store.book()).unwrap();
                for case in &cases {
                    let (persona, speaker, user_texts, reply) = case;
                    let expected = ref_judge_messages(
                        &store, scope, persona, speaker, user_texts, reply, now_base,
                    );
                    let actual =
                        store.judge_messages(scope, persona, speaker, user_texts, reply, now_base);
                    assert_chat_messages_eq(&actual, &expected, "judge_messages key 存在");
                }
                assert_eq!(
                    serde_json::to_string(store.book()).unwrap(),
                    book_before,
                    "judge_messages 不得改动序列化 self.book"
                );
            }
        }
        assert!(!tp.file().exists());
    }
}
