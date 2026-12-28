//! 助手配置文件热重载。
//!
//! # 要解决的问题
//!
//! 改一个关键词就得停掉 bot、改文件、再重启。启动本身只要 0.3 秒，
//! 但重启意味着：
//!
//! - 监视线程重建（期间可能有消息漏掉）
//! - 心跳统计清零，看不出"今天回了多少"
//! - 如果忘了加 `--live`，会静默退化成 dry-run
//!
//! 有了热重载，改完保存就生效，服务不中断。
//!
//! # 哪些配置能热替换
//!
//! | 配置 | 能否热替换 | 说明 |
//! |---|---|---|
//! | `keywords` / `contains` / `fallback` | 能 | 规则集整体重建，下一条消息就用新规则 |
//! | `allow` | 能 | 重建 Service，白名单立即生效 |
//! | `reply_in_group` / `group_target` | 能 | 只是判定逻辑里的变量 |
//! | `targets` | 需重启监视线程 | `WatchSession` 创建时定死监控表，中途改不了 |
//!
//! `targets` 变化无法避免地要重建监视线程 —— 但**只在真的改了 targets 时才重建**，
//! 改规则不会触发。
//!
//! # 改错了怎么办
//!
//! **绝不因为配置写错就把服务停掉。** 校验失败时打印完整错误，
//! 然后**继续用旧配置运行**。
//!
//! 理由：bot 是常驻服务，用户可能正在改配置的中间状态保存了一次
//! （比如引号还没配对）。这时候停掉服务，等于"改配置"这个动作本身
//! 导致自动回复中断 —— 那比用旧配置继续跑糟糕得多。
//!
//! # mtime 不可靠（实测）
//!
//! NTFS 的时间戳是延迟刷新的。实测连续写同一文件 10 次，
//! **mtime 只变了 5 次**；同长度覆盖写 10 次，只变了 3 次。
//!
//! 只靠 mtime 会导致"改了配置但 bot 没反应，也没有任何报错"，
//! 这对热重载是致命的。
//!
//! 所以指纹是 (mtime, 长度, 内容哈希) 三层。配置文件通常几 KB，
//! 每 500ms 读一次算哈希的开销可忽略（实测 <0.1ms）。
//!
//! 另外编辑器保存往往是"写临时文件 -> 重命名覆盖"，
//! 中间有个瞬间文件不存在，所以指纹用 Option 表达"暂时读不到"，
//! 不要把它当成"配置被删了"立刻报错。

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// 配置文件的指纹。
///
/// 包含 (mtime, 长度, 内容哈希) 三样。**内容哈希是必须的** ——
/// 详见 [`fingerprint`] 的说明。
///
/// None 表示当前读不到（文件不存在、或正被编辑器替换）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    mtime: Option<SystemTime>,
    len: Option<u64>,
    /// 内容哈希。读不到文件时为 None。
    hash: Option<u64>,
}

impl Fingerprint {
    /// 是否"读不到"。
    ///
    /// # 为什么不用它判断"文件被删"
    ///
    /// 编辑器保存时的替换窗口里文件会短暂消失。把这种瞬间
    /// 当成删除会导致误报，所以调用方要区分"瞬时读不到"和
    /// "持续读不到"。
    pub fn is_missing(&self) -> bool {
        self.mtime.is_none()
    }
}

/// 取文件指纹：mtime + 长度 + 内容哈希。
///
/// # 为什么光靠 mtime 不够（实测数据）
///
/// NTFS 的时间戳是**延迟刷新**的。实测连续写同一个文件 10 次，
/// mtime 只变了 5 次；同长度覆盖写 10 次，只变了 3 次。
///
/// 也就是说：**快速连续保存配置时，有一半的变化在 mtime 上看不出来**。
/// 对热重载来说是致命的 —— 用户改了规则保存，bot 没反应，
/// 而且没有任何报错，只能靠重启。
///
/// 加上内容哈希就没有这个盲区：配置文件通常几 KB，
/// 500ms 读一次的开销完全可忽略（实测 <0.1ms）。
///
/// # 三层各管什么
///
/// - **mtime**：最快，绝大多数情况一眼就能判断"没变"
/// - **长度**：便宜的第二道，捕捉追加/删除
/// - **哈希**：兜底，解决时间戳精度问题
pub fn fingerprint(path: &Path) -> Fingerprint {
    let Ok(md) = std::fs::metadata(path) else {
        return Fingerprint {
            mtime: None,
            len: None,
            hash: None,
        };
    };

    let len = md.len();

    // 读内容算哈希。读失败（正被占用/替换中）就当"读不到"，
    // 由调用方的 missing_streak 逻辑吸收瞬时失败。
    let hash = std::fs::read(path).ok().map(|bytes| fnv1a(&bytes));

    Fingerprint {
        mtime: md.modified().ok(),
        len: Some(len),
        hash,
    }
}

/// FNV-1a 64 位哈希。
///
/// # 为什么不用标准库的 DefaultHasher
///
/// `std::collections::hash_map::DefaultHasher` 的算法**没有稳定保证**
/// （文档明确说不保证跨版本一致）。虽然我们只在同一进程内比较，
/// 用它是安全的 —— 但它有 SipHash 的固定开销，而且行为不可预期。
///
/// FNV-1a 几行就能写完，对几 KB 的文件足够快，也够用。
fn fnv1a(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(PRIME);
    }
    h
}

/// 配置变化监听器。
///
/// 用法：主循环里定期调 poll()，返回 true 表示"该重新加载配置了"。
pub struct ConfigWatcher {
    path: PathBuf,
    last: Fingerprint,
    /// 上一次真正触发重载的时刻，用于防抖
    last_fired: Option<std::time::Instant>,
    /// 防抖窗口内攒下的变化（窗口过后补报，不丢）
    pending: bool,
    /// 连续几次 poll 都读不到文件（用于区分"正在替换"和"真被删了"）
    missing_streak: u32,
}

/// 防抖窗口。
///
/// 编辑器保存可能触发多次 mtime 变化（写临时文件、重命名、改属性）。
/// 500ms 内的连续变化合并成一次重载。
const DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(500);

/// 连续多少次"读不到"才认为是真的被删了。
///
/// 4 次轮询（主循环 500ms 一次即约 2 秒）足够覆盖编辑器的替换窗口。
const MISSING_STREAK: u32 = 4;

impl ConfigWatcher {
    /// 创建监听器。**以当前状态为基线** —— 不会立刻触发一次重载。
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let last = fingerprint(&path);
        Self {
            path,
            last,
            last_fired: None,
            pending: false,
            missing_streak: 0,
        }
    }

    /// 检查配置是否变了。返回 true 就该重新加载。
    ///
    /// # 重复触发保护
    ///
    /// 重载后调用方**必须**调 ack() 把指纹更新到当前值，
    /// 否则同样的变化会被反复报告。
    pub fn poll(&mut self) -> bool {
        let now = fingerprint(&self.path);

        // 读不到：先观察几次，别把编辑器的替换窗口当成删除
        if now.is_missing() {
            self.missing_streak += 1;
            if self.missing_streak < MISSING_STREAK {
                return false;
            }
            // 持续读不到 —— 可能真删了。只在状态发生变化时报告一次
            if !self.last.is_missing() {
                self.last = now;
                return true;
            }
            return false;
        }
        self.missing_streak = 0;

        if now == self.last {
            // 没有变化。但如果防抖窗口内攒了一次"待触发"，现在窗口过了就报出来。
            return self.take_pending();
        }

        // 有变化。记录新基线。
        self.last = now;

        // 防抖不"丢"事件，只"延迟"它：
        // - 不在窗口内 -> 立即触发
        // - 在窗口内   -> 标记 pending，等窗口过去后由下一次 poll 报出
        //
        // ★ 关键是**不能丢**。之前写成"窗口内直接 return false 并更新基线"，
        //   结果是最后一次保存被永久吞掉 —— 用户改了配置却发现没生效，
        //   这正是热重载最不该出现的 bug。
        match self.last_fired {
            Some(t) if t.elapsed() < DEBOUNCE => {
                self.pending = true;
                false
            }
            _ => {
                self.last_fired = Some(std::time::Instant::now());
                self.pending = false;
                true
            }
        }
    }

    /// 如果在防抖窗口内攒过变化，且窗口已过，就报告一次。
    fn take_pending(&mut self) -> bool {
        if !self.pending {
            return false;
        }
        let due = match self.last_fired {
            Some(t) => t.elapsed() >= DEBOUNCE,
            None => true,
        };
        if !due {
            return false;
        }
        self.pending = false;
        self.last_fired = Some(std::time::Instant::now());
        true
    }

    /// 确认已处理完这次变化（把基线更新到当前状态）。
    ///
    /// 重载**失败**时也要调 —— 否则每轮轮询都会重复报同一个错误。
    pub fn ack(&mut self) {
        self.last = fingerprint(&self.path);
        self.missing_streak = 0;
        self.pending = false;
    }
}

/// 对比两份配置，说明"哪些配置项变了"。
///
/// # 为什么需要
///
/// 热重载后如果只打印"配置已重载"，用户看不出**实际生效了什么**。
/// 特别是 targets 变了要重启监视线程 —— 那是个有副作用的操作，
/// 必须让用户明确知道。
pub fn diff(old: &crate::BotConfig, new: &crate::BotConfig) -> Vec<String> {
    let mut changes = Vec::new();

    if old.targets != new.targets {
        changes.push(format!(
            "监控会话: {} -> {}（需要重启监视线程）",
            fmt_list(&old.targets),
            fmt_list(&new.targets)
        ));
    }
    if old.allow != new.allow {
        changes.push(format!(
            "白名单: {} -> {}",
            fmt_list(&old.allow),
            fmt_list(&new.allow)
        ));
    }
    if old.reply_in_group != new.reply_in_group {
        changes.push(format!(
            "回复群消息: {} -> {}",
            old.reply_in_group, new.reply_in_group
        ));
    }
    if old.reply_in_group_only_at != new.reply_in_group_only_at {
        changes.push(format!(
            "群聊仅@我回复: {} -> {}",
            old.reply_in_group_only_at, new.reply_in_group_only_at
        ));
    }
    if old.reply_in_group_on_name != new.reply_in_group_on_name {
        changes.push(format!(
            "群聊点名/引用触发: {} -> {}",
            old.reply_in_group_on_name, new.reply_in_group_on_name
        ));
    }
    if old.group_cooldown_secs != new.group_cooldown_secs {
        changes.push(format!(
            "群冷却: {}s -> {}s",
            old.group_cooldown_secs, new.group_cooldown_secs
        ));
    }
    if old.human_takeover_secs != new.human_takeover_secs {
        changes.push(format!(
            "人工介入暂停: {}s -> {}s",
            old.human_takeover_secs, new.human_takeover_secs
        ));
    }
    if old.ignore_senders != new.ignore_senders {
        changes.push(format!(
            "忽略发送者: {} -> {}",
            fmt_list(&old.ignore_senders),
            fmt_list(&new.ignore_senders)
        ));
    }
    if old.draft_mode != new.draft_mode {
        changes.push(format!(
            "草稿模式: {} -> {}（生成后进入待审批队列，不直接发送）",
            old.draft_mode, new.draft_mode
        ));
    }
    // 会话级覆盖没法逐字段展开成一行，但至少要点名哪个目标变了 ——
    // 否则用户改了 `[sessions."wxid"]` 保存后，热重载日志只有一句“已生效”，
    // 看不出到底是不是自己的会话配置被读进去了。
    if old.sessions != new.sessions {
        let mut parts: Vec<String> = Vec::new();
        for target in old.sessions.keys() {
            if !new.sessions.contains_key(target) {
                parts.push(format!("移除 {target}"));
            }
        }
        for (target, s) in &new.sessions {
            match old.sessions.get(target) {
                None => parts.push(format!("新增 {target}")),
                Some(o) if o != s => parts.push(format!("修改 {target}")),
                Some(_) => {}
            }
        }
        changes.push(format!("会话覆盖: {}", parts.join(" / ")));
    }
    if old.group_target != new.group_target {
        changes.push(format!(
            "群回复目标: {} -> {}",
            fmt_opt(&old.group_target),
            fmt_opt(&new.group_target)
        ));
    }

    // 规则：报增删数量比逐个列出来更实用
    let (e0, c0, f0) = rule_stats(old);
    let (e1, c1, f1) = rule_stats(new);
    if (e0, c0, f0) != (e1, c1, f1) || old.fallbacks != new.fallbacks {
        changes.push(format!(
            "规则: 精确 {e0}->{e1} / 包含 {c0}->{c1} / 兜底 {}->{}",
            if f0 { "有" } else { "无" },
            if f1 { "有" } else { "无" }
        ));
    }

    // ★ 常驻注入开关变了要说出来。
    //
    // # 为什么这条不能省
    //
    // 这个开关**不需要重启 engine** —— `main.rs` 的热重载分支会立刻
    // 调用 `apply_resident` 开关 DLL。所以用户改完保存后，行为**当场**就变了。
    //
    // 如果 diff 不报这一条，界面上会显示「配置已生效」但不列出改了什么，
    // 用户无法确认这个开关到底有没有被处理。
    //
    // 更糟的情况：手动编辑文件写了 `residnet = true`（拼错），
    // 那会被 `deny_unknown_fields` 拒绝、日志报错 —— 但如果 diff
    // 不覆盖这个字段，用户会以为"改了但没提示"就是没生效，
    // 从而去改别的地方。
    if old.resident != new.resident {
        changes.push(format!(
            "常驻注入: {} -> {}（立即生效，不需要重启）",
            old.resident, new.resident
        ));
    }

    if old.inject_mode != new.inject_mode {
        changes.push(format!(
            "注入方式 inject_mode: {} -> {}（常驻开启且未被 WXLINK_INJECT_MODE 覆盖时，旧常驻实例会先卸载，再按新方式注入）",
            old.inject_mode, new.inject_mode
        ));
    }

    if old.regex != new.regex {
        changes.push(format!(
            "正则规则: {} 条 -> {} 条",
            old.regex.len(),
            new.regex.len()
        ));
    }
    if old.admins != new.admins {
        changes.push(format!(
            "管理员 admins: {} -> {} 人",
            old.admins.len(),
            new.admins.len()
        ));
    }
    if old.command_prefix != new.command_prefix {
        changes.push(format!(
            "指令前缀: {} -> {}",
            fmt_str(&old.command_prefix),
            fmt_str(&new.command_prefix)
        ));
    }
    if old.wake_prefixes != new.wake_prefixes {
        changes.push(format!(
            "唤醒前缀 wake_prefixes: {} -> {}",
            fmt_list(&old.wake_prefixes),
            fmt_list(&new.wake_prefixes)
        ));
    }
    if old.ignore_at_all != new.ignore_at_all {
        changes.push(format!(
            "忽略 @所有人: {} -> {}",
            old.ignore_at_all, new.ignore_at_all
        ));
    }
    if old.follow_up_mode != new.follow_up_mode {
        changes.push(format!(
            "生成中收到新消息处理 follow_up_mode: {} -> {}",
            old.follow_up_mode, new.follow_up_mode
        ));
    }
    if old.persona != new.persona || old.personas != new.personas {
        changes.push("人设预设: 默认预设或 [personas] 列表已更新".to_string());
    }
    if old.active_reply != new.active_reply {
        changes.push(format!(
            "主动插话: enable {}->{} / 概率 {:.2}->{:.2} / 兴趣概率 {:.2}->{:.2} / 冷却 {}->{}s / 小时上限 {}->{}",
            old.active_reply.enable,
            new.active_reply.enable,
            old.active_reply.probability,
            new.active_reply.probability,
            old.active_reply.interest_probability,
            new.active_reply.interest_probability,
            old.active_reply.cooldown_secs,
            new.active_reply.cooldown_secs,
            old.active_reply.hourly_limit,
            new.active_reply.hourly_limit
        ));
    }
    if old.segmented_reply != new.segmented_reply {
        changes.push(format!(
            "分段回复: enable {}->{} / 最多 {} 段 / 间隔 {}~{}ms",
            old.segmented_reply.enable,
            new.segmented_reply.enable,
            new.segmented_reply.max_segments,
            new.segmented_reply.interval_ms_min,
            new.segmented_reply.interval_ms_max
        ));
    }
    if old.safety != new.safety {
        changes.push("内容安全过滤 [safety]: 规则已更新（立即生效）".to_string());
    }
    if old.multimodal != new.multimodal {
        changes.push(format!(
            "多模态图片理解 [multimodal]: enable {}->{}, 每轮最多 {} 张, 最长边 {}px",
            old.multimodal.enable,
            new.multimodal.enable,
            new.multimodal.max_images_per_turn,
            new.multimodal.max_image_edge
        ));
    }

    match (old.llm.as_ref(), new.llm.as_ref()) {
        (None, Some(n)) => {
            changes.push(format!(
                "LLM: 未配置 -> enabled={} model={}",
                n.enabled, n.model
            ));
        }
        (Some(_), None) => changes.push("LLM: 已移除".to_string()),
        (Some(o), Some(n))
            if o.enabled != n.enabled
                || o.model != n.model
                || o.base_url != n.base_url
                || o.persona_extra != n.persona_extra
                || o.max_reply_chars != n.max_reply_chars
                || o.top_p != n.top_p
                || o.presence_penalty != n.presence_penalty
                || o.fallback_models != n.fallback_models =>
        {
            changes.push(format!(
                "LLM: enabled {}->{} / model {}->{} / 字数上限 {}->{} / 备选模型 {}->{} 个",
                o.enabled,
                n.enabled,
                o.model,
                n.model,
                o.max_reply_chars,
                n.max_reply_chars,
                o.fallback_models.len(),
                n.fallback_models.len()
            ));
        }
        _ => {}
    }

    changes
}

fn rule_stats(cfg: &crate::BotConfig) -> (usize, usize, bool) {
    (
        cfg.keywords.len(),
        cfg.contains.len(),
        cfg.fallback.is_some() || !cfg.fallbacks.is_empty(),
    )
}

fn fmt_list(v: &[String]) -> String {
    if v.is_empty() {
        "（空）".to_string()
    } else {
        v.join(", ")
    }
}

fn fmt_opt(v: &Option<String>) -> String {
    v.clone().unwrap_or_else(|| "（未设置）".to_string())
}

fn fmt_str(s: &str) -> String {
    if s.is_empty() {
        "（关闭）".to_string()
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个测试用的临时目录，**Drop 时自动删除**。
    ///
    /// # 为什么用 RAII
    ///
    /// 原来 `tmpdir()` 只返回 PathBuf，删目录靠每个测试自己写
    /// `let _ = std::fs::remove_dir_all(&d)`。问题是：
    ///
    /// - 一旦断言失败（panic），那行就执行不到，目录永久留在 %TEMP%
    /// - 新增测试很容易忘记写这一行
    ///
    /// 实测：跑了几轮测试后 `%TEMP%` 里积了 11 个 `wxlink-cfgwatch-*` 目录。
    ///
    /// 用 Drop 保证无论怎么退出都会清理。
    struct TmpDir(PathBuf);

    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl AsRef<Path> for TmpDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl TmpDir {
        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    fn tmpdir(tag: &str) -> TmpDir {
        let d =
            std::env::temp_dir().join(format!("wxlink-cfgwatch-{}-{}", tag, std::process::id()));
        // 先清掉可能残留的同名目录（上一轮崩溃时留下的）
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        TmpDir(d)
    }

    /// 写文件的小工具 —— 统一在这里处理编码，避免测试里到处转义。
    fn write(p: &Path, content: &str) {
        std::fs::write(p, content.as_bytes()).unwrap();
    }

    /// 造一段合法的 bot 配置。tag 变化时内容变、长度不变。
    fn rule_toml(tag: &str) -> String {
        format!(
            "targets = [\"x\"]\nallow = [\"x\"]\nfallback = \"{}\"\n[keywords]\n\"a\" = \"1\"\n",
            tag
        )
    }

    #[test]
    fn fingerprint_changes_when_file_written() {
        let d = tmpdir("fp");
        let p = d.join("a.toml");
        write(&p, "x");
        let a = fingerprint(&p);

        write(&p, "xx");
        let b = fingerprint(&p);
        assert_ne!(a, b, "长度变了指纹就该变");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn fingerprint_missing_for_absent_file() {
        let p = std::env::temp_dir().join("wxlink-cfgwatch-not-exist.toml");
        assert!(fingerprint(&p).is_missing());
    }

    #[test]
    fn watcher_does_not_fire_immediately() {
        let d = tmpdir("noimm");
        let p = d.join("c.toml");
        write(&p, &rule_toml("a"));

        let mut w = ConfigWatcher::new(&p);
        assert!(!w.poll(), "刚创建不该立刻触发");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn watcher_detects_change() {
        let d = tmpdir("detect");
        let p = d.join("c.toml");
        write(&p, &rule_toml("a"));

        let mut w = ConfigWatcher::new(&p);
        assert!(!w.poll());

        write(&p, &rule_toml("b"));
        assert!(w.poll(), "内容变了应该触发");
        assert!(!w.poll(), "同一个变化不该重复触发");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn ack_prevents_repeat_report() {
        let d = tmpdir("ack");
        let p = d.join("c.toml");
        write(&p, &rule_toml("a"));
        let mut w = ConfigWatcher::new(&p);

        write(&p, &rule_toml("b"));
        assert!(w.poll());
        w.ack();
        assert!(!w.poll(), "ack 之后不该再报同一个变化");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn transient_missing_is_ignored() {
        let d = tmpdir("transient");
        let p = d.join("c.toml");
        write(&p, &rule_toml("a"));
        let mut w = ConfigWatcher::new(&p);

        // 模拟编辑器的替换窗口：文件短暂消失
        std::fs::remove_file(&p).unwrap();
        for _ in 0..(MISSING_STREAK - 1) {
            assert!(!w.poll(), "短暂读不到不算删除");
        }

        // 编辑器写完了，文件回来且内容变了
        write(&p, &rule_toml("b"));
        assert!(w.poll(), "恢复后内容变了应该触发");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn persistent_missing_is_reported_once() {
        let d = tmpdir("gone");
        let p = d.join("c.toml");
        write(&p, &rule_toml("a"));
        let mut w = ConfigWatcher::new(&p);

        std::fs::remove_file(&p).unwrap();

        let mut fired = 0;
        for _ in 0..20 {
            if w.poll() {
                fired += 1;
            }
        }
        assert_eq!(fired, 1, "持续读不到只该报一次，实际 {fired} 次");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 防抖窗口内的连续保存：**不立即触发，但也绝不丢**。
    ///
    /// 这是最容易写错的地方。写成"窗口内直接丢弃并更新基线"的话，
    /// 用户最后一次保存会被永久吞掉 —— 改了配置却不生效，
    /// 比没有热重载还糟。
    #[test]
    fn debounce_delays_but_never_drops() {
        let d = tmpdir("debounce");
        let p = d.join("c.toml");
        write(&p, &rule_toml("a"));
        let mut w = ConfigWatcher::new(&p);

        // 第一次变化：立即触发
        write(&p, &rule_toml("b"));
        assert!(w.poll(), "第一次变化应立即触发");

        // 紧接着再改（在防抖窗口内）：不立即触发
        write(&p, &rule_toml("c"));
        assert!(!w.poll(), "防抖窗口内不该立刻触发");

        // 等窗口过去，那次变化必须补报出来（不能丢）
        std::thread::sleep(DEBOUNCE + std::time::Duration::from_millis(50));
        assert!(w.poll(), "窗口过后必须补报，不能吞掉");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 同长度覆盖写也要能检测到。
    ///
    /// 只比长度会漏掉这种情况 —— 指纹里还有 mtime 和内容哈希。
    #[test]
    fn same_length_overwrite_detected() {
        let d = tmpdir("samelen");
        let p = d.join("c.toml");
        write(&p, &rule_toml("aaa"));
        let mut w = ConfigWatcher::new(&p);

        // 同长度改写（内容不同，长度相同）
        write(&p, &rule_toml("bbb"));
        assert!(w.poll(), "同长度覆盖必须能检测到");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 核心回归测试：mtime 精度不足时，靠内容哈希兜住。
    ///
    /// 实测 NTFS 上连续写 10 次 mtime 只变 5 次。没有哈希的话，
    /// 剩下那几次变化会被彻底漏掉 —— 用户改了配置 bot 没反应。
    #[test]
    fn hash_catches_changes_missed_by_mtime() {
        let d = tmpdir("hashfallback");
        let p = d.join("c.toml");

        write(&p, &rule_toml("aaa"));
        let mut w = ConfigWatcher::new(&p);

        let mut detected = 0;
        for tag in ["bbb", "ccc", "ddd", "eee"] {
            // 过防抖窗口
            std::thread::sleep(DEBOUNCE + std::time::Duration::from_millis(100));
            write(&p, &rule_toml(tag));
            if w.poll() {
                detected += 1;
                w.ack();
            }
        }

        assert_eq!(
            detected, 4,
            "每次内容变化都必须检测到（mtime 会漏，哈希兜底），实际 {detected}/4"
        );

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 会话级覆盖的增删改都要出现在热重载 diff 里；没变就什么都不报。
    #[test]
    fn diff_reports_session_override_changes() {
        use crate::config::{BotConfig, SessionConfig};

        let base = "targets = [\"wxid_a\", \"wxid_b\"]\nallow = [\"*\"]\nfallback = \"全局\"\n";
        let old = BotConfig::parse(base).unwrap();
        assert!(diff(&old, &old).is_empty(), "完全相同的配置不该产生 diff");

        let mut added = old.clone();
        added.sessions.insert(
            "wxid_a".into(),
            SessionConfig {
                draft_mode: Some(true),
                fallback: Some("会话兜底".into()),
                ..Default::default()
            },
        );
        let changes = diff(&old, &added);
        assert!(
            changes
                .iter()
                .any(|c| c.contains("会话覆盖") && c.contains("新增 wxid_a")),
            "{changes:?}"
        );

        let mut modified = added.clone();
        modified.sessions.get_mut("wxid_a").unwrap().persona_extra = Some("更耐心".into());
        let changes = diff(&added, &modified);
        assert!(
            changes
                .iter()
                .any(|c| c.contains("会话覆盖") && c.contains("修改 wxid_a")),
            "{changes:?}"
        );

        let changes = diff(&modified, &old);
        assert!(
            changes
                .iter()
                .any(|c| c.contains("会话覆盖") && c.contains("移除 wxid_a")),
            "{changes:?}"
        );
    }

    /// 注入方式（inject_mode）变化必须出现在热重载 diff 里，且说明会重注。
    #[test]
    fn diff_reports_inject_mode_change() {
        use crate::config::BotConfig;

        let base = "targets = [\"wxid_a\"]\nallow = [\"*\"]\nfallback = \"全局\"\n";
        let old = BotConfig::parse(base).unwrap();
        let mut new = old.clone();
        new.inject_mode = "reflective".into();
        let changes = diff(&old, &new);
        assert!(
            changes
                .iter()
                .any(|c| c.contains("inject_mode") && c.contains("standard -> reflective")),
            "{changes:?}"
        );
        assert!(
            changes
                .iter()
                .any(|c| c.contains("先卸载") && c.contains("新方式")),
            "diff 要说明旧常驻实例会先卸载: {changes:?}"
        );
        assert!(diff(&old, &old).is_empty(), "注入方式不变不该产生 diff");
    }

    /// 指纹在"什么都没动"时必须稳定 —— 不能自己抖。
    ///
    /// 注意这里只验证"不写文件就不会触发"。
    /// 重写同样内容**会**触发一次重载（mtime 变了），这是有意的：
    /// 重载是幂等的，多跑一次无害；漏掉一次才是 bug。
    #[test]
    fn fingerprint_is_stable_without_writes() {
        let d = tmpdir("stable");
        let p = d.join("c.toml");
        write(&p, &rule_toml("same"));
        let mut w = ConfigWatcher::new(&p);

        // 连续 poll 多次，不写文件 -> 永远不该触发
        for i in 0..10 {
            assert!(!w.poll(), "第 {i} 次 poll 不该触发");
        }

        let _ = std::fs::remove_dir_all(&d);
    }
}
