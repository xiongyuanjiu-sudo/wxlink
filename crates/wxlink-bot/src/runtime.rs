//! 单条消息的处理逻辑（bin 和 engine 共用）。
//!
//! # 为什么要单独抽出来
//!
//! 这段逻辑原本在 wxlink-bot 的 main.rs 里，engine 要用就得抄一遍。
//! 抄一遍意味着「自己发的消息要过滤」「不能用 sender_id 当发送目标」
//! 「白名单在发送前再查一次」这些**安全规则各写两遍** ——
//! 只要有一遍写漏，就是一个死循环或者一次误发送。
//!
//! 两个宿主共用这里的来源与执行适配。会话策略、上下文和决策由助手库处理。
//!
//! # 两种宿主的差异
//!
//! - wxlink-bot.exe：把 Outcome 打印成终端文字
//! - wxlink-engine：把 Outcome 广播成 decision 事件给 GUI
//!
//! 两者拿到的判断结果完全一致。

use std::time::Instant;

use crate::{source::Source, MessageSource};
use wxlink_assistant::decision::{evaluate_turn, DecisionRuntime, Evaluation};
pub use wxlink_assistant::decision::{
    extract_quote_reply_body, group_message_triggered, group_message_triggered_for,
    is_sender_ignored, RuntimeGate,
};
use wxlink_message::{MessageRow, WatchedMessage};

use crate::config::BotConfig;
use crate::context::{self, Turn};
use crate::responder::{ReplySource, Responder};
use wxlink_assistant::mood_store::{MemoryScope, MoodStore};

/// 从库里读多少条历史作为候选。
///
/// # 为什么是固定值而不是配置项
///
/// 这个数**不影响最终 prompt 大小** —— `context_tokens` 才是那个开关。
/// 它只决定"给压缩算法多少原料"：读 400 条进来，最后可能只留下 30 条。
///
/// 做成配置项只会让人困惑（「我调这个为什么不影响 token 数？」），
/// 所以写死。
///
/// 400 条的实测代价：本地库查询约几十毫秒，相比一次 LLM 调用的
/// 1.7 秒可以忽略。而它带来的好处是「聊了一整天，模型仍知道你早上说过什么」。
const HISTORY_WINDOW: usize = 400;

/// 一次消息处理的结局。
///
/// # 为什么用枚举而不是 Option/字符串
///
/// 宿主需要根据**具体的失败原因**决定怎么展示：
/// 「自己发的消息」是正常跳过（不该显示成错误），
/// 「发送失败」是真错误（要标红）。
/// 用字符串的话调用方只能靠 contains 判断，很脆弱。
#[derive(Debug, Clone)]
pub enum Outcome {
    /// 已发送成功。
    Replied {
        target: String,
        text: String,
        source: ReplySource,
        /// LLM 耗时（毫秒），规则命中时为 None
        llm_ms: Option<u64>,
        seq: Option<u64>,
    },
    /// 规则/模型出了回复，但当前是 dry-run，没有真发。
    DryRun {
        target: String,
        text: String,
        source: ReplySource,
        llm_ms: Option<u64>,
    },
    /// 规则/模型出了回复，但配置开启了 draft_mode：已进入待审批队列，没有真发。
    Drafted {
        target: String,
        text: String,
        source: ReplySource,
        llm_ms: Option<u64>,
    },
    /// 主动跳过（不是错误）。
    Skipped { reason: String },
    /// 尝试了但失败。
    Failed { reason: String },
}

impl Outcome {
    /// 是否产生了一条回复（真发、dry-run 或进入草稿队列都算）。
    pub fn has_reply(&self) -> bool {
        matches!(
            self,
            Self::Replied { .. } | Self::DryRun { .. } | Self::Drafted { .. }
        )
    }

    /// 供 GUI 显示的简短标签。
    pub fn label(&self) -> &'static str {
        match self {
            Self::Replied { .. } => "replied",
            Self::DryRun { .. } => "dry_run",
            Self::Drafted { .. } => "drafted",
            Self::Skipped { .. } => "skipped",
            Self::Failed { .. } => "failed",
        }
    }
}

/// 统计计数。
///
/// # 为什么单独有一个 dry_runs
///
/// dry-run 走完了完整的决策流程（选中规则、调模型、查白名单），
/// 只是最后一步没发。它既不是 sent，也不该算 skipped ——
/// 算 skipped 的话用户看到「跳过 5 条」，会以为规则没命中，
/// 实际是**规则命中了、只是没开 live**。
///
/// 实测事故：用户开了自动回复却「一条都没回」，界面显示
/// 「发 0 / 跳 0」，看起来像什么都没发生。真相是两条消息都
/// 产出了回复，只是 dry-run 把它们挡在了发送前一步。
/// 单独计数才能在顶栏说出这句话：「有 2 条回复没发出去」。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub received: u64,
    pub sent: u64,
    /// 产出了回复但因为是 draft_mode 进入了待审批队列。
    ///
    /// 单独计数而不是混进 dry_runs：dry-run 是「没开 live」，草稿是
    /// 「开了 draft_mode，等人工批准」，两者下一步动作完全不同。
    pub drafted: u64,
    /// 产出了回复但因为是 dry-run 没有发送。
    pub dry_runs: u64,
    pub skipped: u64,
    pub failed: u64,
}

/// 自动回复沙盒试算结果（不真正发微信，也不改动心情账本或统计计数）。
#[derive(Debug, Clone)]
pub struct PreviewResult {
    pub target: String,
    pub is_group: bool,
    pub speaker: String,
    pub reply: Option<String>,
    pub source: Option<ReplySource>,
    pub llm_ms: Option<u64>,
    pub stats: Option<context::Stats>,
    pub system_preview: String,
    pub note: Option<String>,
}

/// `decide_message` 的纯决策产物：外部副作用（入草稿、真发微信）交给宿主执行。
///
/// 为什么拆开：engine 里自动回复必须走 engine 内核统一真发（白名单/护栏/常驻预热），
/// 而 `BotRuntime::handle` 直接调 `host.service.send` 会绕过这些闸门；拆成「决策步 +
/// 完成回执」后，宿主先拿 `BotStep`（借用结束），再自由调用宿主发送，最后调 `finish_*` 记账。
/// `decide_message` 只记 `received` 和「未产出回复的 skipped」；`drafted/dry_runs/sent/failed`
/// 统一在各 `finish_*` 中记，保证每条消息只计一次且与旧 `handle` 完全一致。
#[derive(Debug, Clone)]
pub enum BotStep {
    Skip {
        reason: String,
    },
    Draft {
        target: String,
        text: String,
        source: ReplySource,
        llm_ms: Option<u64>,
        incoming_text: String,
    },
    DryRun {
        target: String,
        text: String,
        source: ReplySource,
        llm_ms: Option<u64>,
    },
    Live {
        target: String,
        text: String,
        source: ReplySource,
        llm_ms: Option<u64>,
        is_group: bool,
        speaker: String,
        user_text: String,
    },
}

/// 真发完成记账所需的上下文（收进结构体避免 `too_many_arguments`，字段与 `BotStep::Live` 一致）。
#[derive(Debug, Clone)]
pub struct LiveReplyMeta {
    pub target: String,
    pub text: String,
    pub source: ReplySource,
    pub llm_ms: Option<u64>,
    pub is_group: bool,
    pub speaker: String,
    pub user_text: String,
}

/// 宿主持有反查表、读取服务和执行状态，纯决策无需构建这些资源。
pub struct BotRuntime {
    runtime: DecisionRuntime,
    source: Source,
    live: bool,
    stats: Stats,
    /// 最近一次上下文组装的统计。
    last_context: Option<context::Stats>,
    /// 实例级心情账本（不与其他 `BotRuntime` 或进程全局单例共享内存/路径状态）。
    mood_store: std::sync::Arc<std::sync::Mutex<MoodStore>>,
    /// 后台心情评估任务发送端（惰性创建；`BotRuntime` 析构时随 Sender drop 关闭线程）。
    #[cfg(feature = "host")]
    mood_judge_tx: Option<std::sync::mpsc::Sender<JudgeTask>>,
}

#[cfg(feature = "host")]
struct JudgeTask {
    client: wxlink_core::llm::Client,
    target: String,
    persona_name: String,
    speaker_name: String,
    user_text: String,
    reply: String,
}

impl BotRuntime {
    /// 建运行时。
    ///
    /// # live 的默认值
    ///
    /// **默认 false（dry-run）**。发送不可撤销，必须显式打开。
    #[cfg(feature = "host")]
    pub fn new(cfg: BotConfig) -> Result<Self, String> {
        let source = crate::source::Wechat::connect(&cfg)?;
        Ok(Self::build(cfg, source))
    }

    /// 使用调用方提供的只读后端 `Service` 构建（engine 传 `read_service()` 共享快照缓存与后端切换）。
    #[cfg(feature = "host")]
    pub fn new_with_service(
        cfg: BotConfig,
        service: wxlink_core::service::Service,
    ) -> Result<Self, String> {
        let source = crate::source::Wechat::connect_with_service(&cfg, service)?;
        Ok(Self::build(cfg, source))
    }

    /// 外部来源只生成草稿或试运行结果。模型自动关闭，不读本机记忆。
    pub fn with_source(
        mut cfg: BotConfig,
        reader: impl MessageSource + Send + Sync + 'static,
    ) -> Self {
        let mut source = Source::Offline(Box::new(reader));
        source.configure(&mut cfg);
        Self::build(cfg, source)
    }

    fn build(cfg: BotConfig, source: Source) -> Self {
        let mood_path = crate::paths::mood_state_path(&BotConfig::default_path());
        Self {
            runtime: DecisionRuntime::new(cfg),
            source,
            live: false,
            stats: Stats::default(),
            last_context: None,
            mood_store: std::sync::Arc::new(std::sync::Mutex::new(MoodStore::open(mood_path))),
            #[cfg(feature = "host")]
            mood_judge_tx: None,
        }
    }

    /// 测试或宿主显式指定本实例的心情账本路径（默认路径只按纯函数计算，不读写进程全局变量）。
    pub fn with_mood_store_path(mut self, path: &std::path::Path) -> Self {
        self.mood_store = std::sync::Arc::new(std::sync::Mutex::new(MoodStore::open(path)));
        self
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    pub fn live(&self) -> bool {
        self.live
    }

    pub fn set_live(&mut self, live: bool) {
        self.live = live && !self.source.offline();
    }

    pub fn config(&self) -> &BotConfig {
        self.runtime.config()
    }

    pub fn contact_count(&self) -> usize {
        self.source.reader().contact_count()
    }

    /// LLM 为什么没启用（None = 正常，或没配 LLM）。
    ///
    /// 透传给 engine 的 bot_status，界面据此提示用户。
    pub fn llm_disabled_reason(&self) -> Option<&str> {
        self.runtime.responder().llm_disabled_reason()
    }

    /// LLM 是否真的在用。
    pub fn llm_enabled(&self) -> bool {
        self.runtime.responder().llm_enabled()
    }

    /// LLM 配额配置（给状态查询用）。
    ///
    /// # 为什么要暴露
    ///
    /// GUI 要显示「今天用了多少 / 上限多少」。
    /// 配额状态本身存在 core 的 quota 模块里，但**配置**在 responder 里，
    /// 所以要把配置拿出来一起算快照。
    #[cfg(feature = "host")]
    pub fn quota_config(&self) -> &wxlink_core::quota::QuotaConfig {
        self.runtime.responder().quota_config()
    }

    /// 热替换配置。
    ///
    /// # 不重建 ReverseMap
    ///
    /// 反查表是「联系人 -> 表名」的映射，和规则/白名单无关。
    /// 重建它要 1.2 秒，改个关键词不该付这个代价。
    pub fn reload(&mut self, mut cfg: BotConfig) {
        self.source.configure(&mut cfg);
        self.runtime.reload(cfg);
    }

    /// 最近一次上下文组装的统计（给界面显示用了多少 token、压缩了多少）。
    ///
    /// # 为什么要留这个
    ///
    /// 「模型回复变笨了」最可能的原因是上下文被压缩掉了关键信息，
    /// 而用户在界面上完全看不到这件事。有这个数字至少能回答
    /// 「这次带了 1.2 万 token / 上限 15 万，折掉 30 条老消息」。
    pub fn last_context(&self) -> Option<context::Stats> {
        self.last_context
    }

    pub fn muted_targets(&self) -> Vec<String> {
        self.runtime.gate.muted_targets()
    }

    pub fn set_muted(&mut self, target: &str, muted: bool) -> bool {
        self.runtime.gate.set_muted(target, muted)
    }

    pub fn active_takeovers(&mut self) -> Vec<(String, u64)> {
        self.runtime.gate.active_takeovers(Instant::now())
    }

    pub fn active_takeovers_peek(&self) -> Vec<(String, u64)> {
        self.runtime.gate.peek_takeovers(Instant::now())
    }

    pub fn clear_takeover(&mut self, target: &str) -> bool {
        self.runtime.gate.clear_takeover(target)
    }

    /// 通知运行时有一笔 bot 侧的真实发送（来自 engine 的草稿审批）。
    ///
    /// # 为什么必须通知
    ///
    /// 1. 群聊冷却要把这次发送算成一次回复；
    /// 2. 监视线程随后看到这条自身消息时，要靠回声去重吞掉，
    ///    否则会被误判成「人工介入」而触发接管暂停。
    pub fn record_sent(&mut self, target: &str, text: &str, is_group: bool) {
        self.runtime
            .gate
            .record_bot_send(target, text, Instant::now(), is_group);
    }

    /// 沙盒试算（只读构造上下文并返回模拟回复与 system 预览，不触发实际发送或写入 MoodBook）。
    pub fn preview_reply(
        &self,
        target: &str,
        text: &str,
        sender: Option<&str>,
        is_group_override: Option<bool>,
    ) -> PreviewResult {
        let mut note = None;
        let history = if (self.source.offline() || self.llm_enabled()) && !target.trim().is_empty()
        {
            match self.source.reader().read_messages(target, HISTORY_WINDOW) {
                Ok(rows) => context::turns_from_rows(&rows),
                Err(e) => {
                    note = Some(format!("历史读取失败，按空历史试算: {e}"));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        preview(
            self.runtime.responder(),
            target,
            text,
            sender,
            is_group_override,
            (history, note),
            if self.source.offline() {
                None
            } else {
                Some(self.mood_store.as_ref())
            },
        )
    }

    /// 处理一条消息（独立 wxlink-bot 与旧调用方入口）。
    ///
    /// engine 线上改用 `decide_message` + `finish_step_*` 以便真发走 engine 内核；
    /// 本方法内部复用同一套决策与记账，统计和 `Outcome` 与拆分前完全一致。
    pub fn handle(&mut self, msg: &WatchedMessage) -> Outcome {
        match self.decide_message(msg) {
            BotStep::Skip { reason } => Outcome::Skipped { reason },
            BotStep::Draft {
                target,
                text,
                source,
                llm_ms,
                ..
            } => self.finish_step_draft(target, text, source, llm_ms),
            BotStep::DryRun {
                target,
                text,
                source,
                llm_ms,
            } => self.finish_step_dry_run(target, text, source, llm_ms),
            BotStep::Live {
                target,
                text,
                source,
                llm_ms,
                is_group,
                speaker,
                user_text,
            } => self.handle_live_standalone(LiveReplyMeta {
                target,
                text,
                source,
                llm_ms,
                is_group,
                speaker,
                user_text,
            }),
        }
    }

    fn handle_live_standalone(&mut self, meta: LiveReplyMeta) -> Outcome {
        #[cfg(feature = "host")]
        if let Source::Wechat(host) = &self.source {
            // 先把结果取成拥有所有权的局部变量再结束对 self.source 的借用，才能接着 &mut self 记账。
            let sent = host.service.send(&meta.target, &meta.text);
            return match sent {
                Ok(o) => self.finish_step_live_ok(meta, o.seq),
                Err(e) => self.finish_step_live_err(format!("发送失败: {e}")),
            };
        }
        self.finish_step_dry_run(meta.target, meta.text, meta.source, meta.llm_ms)
    }

    /// 只做评估与分类，不做草稿落盘或微信发送。
    pub fn decide_message(&mut self, msg: &WatchedMessage) -> BotStep {
        self.stats.received += 1;

        let source = self.source.reader();
        let offline = self.source.offline();
        let resolved = source.resolve(&msg.table).ok_or_else(|| {
            format!(
                "无法从表 {} 反查出会话（反查表有 {} 个联系人，可能需要重建）",
                msg.table,
                source.contact_count()
            )
        });
        let read_history = offline || self.llm_enabled();
        let mood_store = std::sync::Arc::clone(&self.mood_store);
        let result = self.runtime.evaluate(
            msg,
            resolved,
            |target| {
                if !read_history {
                    return Ok(Vec::new());
                }
                match source.read_messages(target, HISTORY_WINDOW) {
                    Ok(rows) => Ok(rows),
                    Err(e) if offline => Err(format!("历史读取失败: {e}")),
                    Err(e) => {
                        tracing::warn!("历史读取失败，沿用空历史: {e}");
                        Ok(Vec::new())
                    }
                }
            },
            |group, target, id| {
                if offline {
                    None
                } else {
                    let store = mood_store.lock().unwrap_or_else(|e| e.into_inner());
                    load_state_block(&store, group, target, id)
                }
            },
        );
        let Evaluation {
            target,
            is_group,
            current,
            context,
            decision,
            draft,
            ..
        } = match result {
            Ok(value) => value,
            Err(reason) => {
                self.stats.skipped += 1;
                return BotStep::Skip { reason };
            }
        };
        self.last_context = Some(context.stats);
        drop(context);
        let Some(decision) = decision else {
            self.stats.skipped += 1;
            return BotStep::Skip {
                reason: "规则没命中，且没有兜底/LLM".into(),
            };
        };

        // 草稿模式优先于 live / dry-run：即使开了 live，也要先让人看到再决定发不发。
        // 按目标会话解析：会话可以单独开启/关闭草稿模式。
        if draft {
            return BotStep::Draft {
                target,
                text: decision.text,
                source: decision.source,
                llm_ms: decision.llm_ms,
                incoming_text: msg.text.clone(),
            };
        }

        if self.live && !self.source.offline() {
            return BotStep::Live {
                target,
                text: decision.text,
                source: decision.source,
                llm_ms: decision.llm_ms,
                is_group,
                speaker: current.speaker,
                user_text: current.text,
            };
        }
        BotStep::DryRun {
            target,
            text: decision.text,
            source: decision.source,
            llm_ms: decision.llm_ms,
        }
    }

    /// 宿主已成功把草稿放入队列后调用（草稿落盘由宿主完成）。
    pub fn finish_step_draft(
        &mut self,
        target: String,
        text: String,
        source: ReplySource,
        llm_ms: Option<u64>,
    ) -> Outcome {
        self.stats.drafted += 1;
        Outcome::Drafted {
            target,
            text,
            source,
            llm_ms,
        }
    }

    pub fn finish_step_dry_run(
        &mut self,
        target: String,
        text: String,
        source: ReplySource,
        llm_ms: Option<u64>,
    ) -> Outcome {
        self.stats.dry_runs += 1;
        Outcome::DryRun {
            target,
            text,
            source,
            llm_ms,
        }
    }

    pub fn finish_step_live_ok(&mut self, meta: LiveReplyMeta, seq: Option<u64>) -> Outcome {
        self.stats.sent += 1;
        self.record_sent(&meta.target, &meta.text, meta.is_group);
        #[cfg(feature = "host")]
        self.update_mood_after_reply(
            &meta.target,
            &meta.speaker,
            &meta.user_text,
            &meta.text,
            meta.is_group,
        );
        Outcome::Replied {
            target: meta.target,
            text: meta.text,
            source: meta.source,
            llm_ms: meta.llm_ms,
            seq,
        }
    }

    pub fn finish_step_live_err(&mut self, reason: String) -> Outcome {
        self.stats.failed += 1;
        Outcome::Failed { reason }
    }

    #[cfg(feature = "host")]
    fn update_mood_after_reply(
        &mut self,
        target: &str,
        speaker_name: &str,
        user_text: &str,
        reply: &str,
        is_group: bool,
    ) {
        if is_group {
            return;
        }
        let Some(client) = self.runtime.responder().judge_client_for(target).cloned() else {
            return;
        };
        let persona_name = self
            .runtime
            .config()
            .persona
            .clone()
            .unwrap_or_else(|| crate::persona::NAME.to_string());

        if self.mood_judge_tx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<JudgeTask>();
            let store_arc = std::sync::Arc::clone(&self.mood_store);
            let spawned = std::thread::Builder::new()
                .name("bot-mood-judge".into())
                .spawn(move || {
                    for task in rx {
                        let scope = MemoryScope::private("", &task.target);
                        let now = context::unix_now().saturating_mul(1000);
                        // 短锁拼 prompt 后立即放锁，HTTP 调用期间绝不占心情账本锁。
                        let msgs = {
                            let guard = store_arc.lock().unwrap_or_else(|e| e.into_inner());
                            guard.judge_messages(
                                &scope,
                                &task.persona_name,
                                &task.speaker_name,
                                std::slice::from_ref(&task.user_text),
                                &task.reply,
                                now,
                            )
                        };
                        let Ok(resp) = task.client.complete(msgs) else {
                            continue;
                        };
                        let Some(jr) = crate::mood::parse_judge(&resp.text) else {
                            continue;
                        };
                        let mut guard = store_arc.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = guard.apply_judged(&scope, &jr, now, None);
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!("启动后台心情评估线程失败: {e}");
                return;
            }
            self.mood_judge_tx = Some(tx);
        }

        if let Some(tx) = self.mood_judge_tx.as_ref() {
            let _ = tx.send(JudgeTask {
                client,
                target: target.to_string(),
                persona_name,
                speaker_name: speaker_name.to_string(),
                user_text: user_text.to_string(),
                reply: reply.to_string(),
            });
        }
    }

    /// 判断某条历史行是否是本机发的（给 GUI 分组用）。
    ///
    /// 抽出来是为了让宿主不用记 `is_self` 的语义。
    pub fn is_self(row: &MessageRow) -> bool {
        row.is_self
    }
}

/// 复用同一套组装与决策逻辑，为运行中或离线配置提供只读试算（不写 MoodBook、不发微信）。
pub fn preview_with_responder(
    responder: &Responder,
    target: &str,
    text: &str,
    sender: Option<&str>,
    is_group_override: Option<bool>,
    turns: Vec<Turn>,
    note: Option<String>,
) -> PreviewResult {
    // 无宿主 MoodStore 时按纯路径函数临时只读打开同一状态文件（state_block_for 只读不写盘、不插默认项）。
    let local_store = std::sync::Arc::new(std::sync::Mutex::new(MoodStore::open(
        crate::paths::mood_state_path(&BotConfig::default_path()),
    )));
    preview(
        responder,
        target,
        text,
        sender,
        is_group_override,
        (turns, note),
        Some(local_store.as_ref()),
    )
}

#[allow(clippy::too_many_arguments)]
fn preview(
    responder: &Responder,
    target: &str,
    text: &str,
    sender: Option<&str>,
    is_group_override: Option<bool>,
    (turns, note): (Vec<Turn>, Option<String>),
    mood_store: Option<&std::sync::Mutex<MoodStore>>,
) -> PreviewResult {
    let is_group = is_group_override
        .unwrap_or_else(|| target.ends_with("@chatroom") || target.starts_with("Msg_"));
    let raw_sender = sender.map(str::trim).filter(|s| !s.is_empty());
    let speaker_name = raw_sender
        .filter(|s| !context::looks_like_wxid(s))
        .unwrap_or(context::ANONYMOUS);
    let mut current = Turn::new(speaker_name, false, text.trim()).with_time(context::unix_now());
    if let Some(id) = raw_sender.filter(|s| wxlink_message::is_wechat_username(s)) {
        current = current.with_speaker_id(id);
    }
    // 计算状态块后立即释放锁，再进入可能较慢的模型调用。
    let state_block = mood_store.and_then(|arc| {
        let store = arc.lock().unwrap_or_else(|e| e.into_inner());
        load_state_block(&store, is_group, target, current.speaker_id.as_deref())
    });
    let (prepared, decision) = evaluate_turn(
        responder,
        target,
        is_group,
        &current,
        turns,
        state_block.as_ref(),
    );
    let system_preview = prepared
        .messages
        .first()
        .map(|m| m.content.clone())
        .unwrap_or_default();

    PreviewResult {
        target: target.to_string(),
        is_group,
        speaker: speaker_name.to_string(),
        reply: decision.as_ref().map(|d| d.text.clone()),
        source: decision.as_ref().map(|d| d.source),
        llm_ms: decision.as_ref().and_then(|d| d.llm_ms),
        stats: Some(prepared.stats),
        system_preview,
        note,
    }
}

/// 私聊读完整心情与记忆；群聊不读私聊心情，仅在认出当前群友 wxid 时读取其长期记忆与专属昵称。
fn load_state_block(
    store: &MoodStore,
    is_group: bool,
    target: &str,
    speaker_id: Option<&str>,
) -> Option<context::StateBlock> {
    if !is_group {
        return store.state_block_for(
            &MemoryScope::private("", target),
            context::unix_now().saturating_mul(1000),
        );
    }
    let id = speaker_id.map(str::trim).filter(|s| !s.is_empty())?;
    let (facts, nickname) = store.facts_and_nickname(&MemoryScope::private("", id));
    if facts.is_empty() && nickname.trim().is_empty() {
        return None;
    }
    Some(context::StateBlock {
        mood: String::new(),
        memories: facts,
        intimacy: String::new(),
        nickname,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_labels_match_protocol() {
        // 这些标签直接进 decision 事件的 action 字段，GUI 按它分支
        assert_eq!(
            Outcome::Skipped {
                reason: String::new()
            }
            .label(),
            "skipped"
        );
        assert_eq!(
            Outcome::Failed {
                reason: String::new()
            }
            .label(),
            "failed"
        );
        assert_eq!(
            Outcome::Replied {
                target: String::new(),
                text: String::new(),
                source: ReplySource::Exact,
                llm_ms: None,
                seq: None
            }
            .label(),
            "replied"
        );
        assert_eq!(
            Outcome::Drafted {
                target: String::new(),
                text: String::new(),
                source: ReplySource::Llm,
                llm_ms: Some(10),
            }
            .label(),
            "drafted"
        );
    }

    #[test]
    fn dry_run_counts_as_reply() {
        let o = Outcome::DryRun {
            target: "x".into(),
            text: "y".into(),
            source: ReplySource::Fallback,
            llm_ms: None,
        };
        assert!(o.has_reply(), "dry-run 也产生了回复（只是没发）");
    }

    #[test]
    fn drafted_counts_as_reply_and_has_own_stat() {
        let o = Outcome::Drafted {
            target: "x".into(),
            text: "y".into(),
            source: ReplySource::Llm,
            llm_ms: Some(42),
        };
        assert!(o.has_reply(), "草稿也是产出了一条回复，只是等人工批准");
        let mut s = Stats::default();
        s.drafted += 1;
        assert_eq!(s.drafted, 1);
        assert_eq!(s.dry_runs, 0, "草稿不该混进 dry-run 计数");
        assert_eq!(s.sent, 0, "草稿没有真发");
    }

    /// dry-run 必须单独计数 —— 不能混进 skipped。
    ///
    /// # 为什么这个区分重要
    ///
    /// 混进 skipped 的话，界面会显示「跳过 2 条」。
    /// 用户看到「跳过」的第一反应是「规则没命中」，然后去改关键词 ——
    /// 而真相是规则命中了、模型也回了，只是没开 live。
    /// 两个数字指向完全相反的排查方向。
    #[test]
    fn stats_has_separate_dry_run_counter() {
        let s = Stats::default();
        assert_eq!(s.dry_runs, 0);
        assert_eq!(s.sent, 0);
        assert_eq!(s.skipped, 0);

        // 这个字段必须能被独立累加（不借用 skipped）
        let mut s = Stats::default();
        s.dry_runs += 1;
        assert_eq!(s.dry_runs, 1);
        assert_eq!(s.skipped, 0, "dry-run 不该计入 skipped");
    }

    #[test]
    fn skipped_does_not_count_as_reply() {
        assert!(!Outcome::Skipped { reason: "x".into() }.has_reply());
    }

    struct RuleSource;
    impl MessageSource for RuleSource {
        fn resolve(&self, table: &str) -> Option<&str> {
            (table == "Msg_demo").then_some("wxid_demo")
        }
        fn contact_count(&self) -> usize {
            1
        }
        fn read_messages(&self, _target: &str, _limit: usize) -> Result<Vec<MessageRow>, String> {
            Ok(Vec::new())
        }
    }

    fn rule_cfg() -> BotConfig {
        BotConfig::parse("targets=['wxid_demo']\nallow=['wxid_demo']\n[keywords]\nping='pong'\n")
            .unwrap()
    }

    fn rule_msg(text: &str, is_self: bool) -> WatchedMessage {
        WatchedMessage {
            db: "message_0.db".into(),
            table: "Msg_demo".into(),
            local_id: "1".into(),
            sender_id: "2".into(),
            is_self,
            local_type: 1,
            create_time: 1_700_000_000,
            kind: "text".into(),
            text: text.into(),
            group_sender: None,
            sender_name: Some("小林".into()),
            at_users: Vec::new(),
            own_wxid: None,
            sender_wxid: Some("wxid_demo".into()),
            quote_sender: None,
            quote_text: None,
            server_id: None,
            revoke_target_id: None,
        }
    }

    /// 与 engine 线上 `Engine::process_event` 完全相同的步进应用方式（只把发送换成 fake 闭包）。
    fn apply_step_like_engine(
        rt: &mut BotRuntime,
        step: BotStep,
        send_live: impl FnOnce(&str, &str) -> Result<Option<u64>, String>,
    ) -> Outcome {
        match step {
            BotStep::Skip { reason } => Outcome::Skipped { reason },
            BotStep::Draft {
                target,
                text,
                source,
                llm_ms,
                ..
            } => rt.finish_step_draft(target, text, source, llm_ms),
            BotStep::DryRun {
                target,
                text,
                source,
                llm_ms,
            } => rt.finish_step_dry_run(target, text, source, llm_ms),
            BotStep::Live {
                target,
                text,
                source,
                llm_ms,
                is_group,
                speaker,
                user_text,
            } => {
                let meta = LiveReplyMeta {
                    target,
                    text,
                    source,
                    llm_ms,
                    is_group,
                    speaker,
                    user_text,
                };
                match send_live(&meta.target, &meta.text) {
                    Ok(seq) => rt.finish_step_live_ok(meta, seq),
                    Err(reason) => rt.finish_step_live_err(reason),
                }
            }
        }
    }

    #[test]
    fn decide_and_finish_matches_handle_stats_for_dry_run_draft_and_skip() {
        // 1) dry-run 命中
        let mut a = BotRuntime::with_source(rule_cfg(), RuleSource);
        let mut b = BotRuntime::with_source(rule_cfg(), RuleSource);
        let msg = rule_msg("ping", false);
        let oa = a.handle(&msg);
        let step = b.decide_message(&msg);
        let ob = apply_step_like_engine(&mut b, step, |_, _| Ok(Some(1)));
        assert_eq!(oa.label(), "dry_run");
        assert_eq!(oa.label(), ob.label());
        assert_eq!(a.stats(), b.stats());
        assert_eq!(a.stats().dry_runs, 1);

        // 2) draft_mode 入草稿
        let mut cfg_d = rule_cfg();
        cfg_d.draft_mode = true;
        let mut a = BotRuntime::with_source(cfg_d.clone(), RuleSource);
        let mut b = BotRuntime::with_source(cfg_d, RuleSource);
        let oa = a.handle(&msg);
        let step = b.decide_message(&msg);
        assert!(
            matches!(step, BotStep::Draft { ref text, .. } if text == "pong"),
            "决策步必须保留草稿内容"
        );
        let ob = apply_step_like_engine(&mut b, step, |_, _| panic!("草稿绝不能走真发回调"));
        assert_eq!(oa.label(), "drafted");
        assert_eq!(oa.label(), ob.label());
        assert_eq!(a.stats(), b.stats());
        assert_eq!(a.stats().drafted, 1);

        // 3) 跳过（自己发的消息 / 规则未命中）
        let self_msg = rule_msg("ping", true);
        let oa = a.handle(&self_msg);
        let step = b.decide_message(&self_msg);
        let ob = apply_step_like_engine(&mut b, step, |_, _| Ok(Some(1)));
        assert_eq!(oa.label(), "skipped");
        assert_eq!(oa.label(), ob.label());
        assert_eq!(a.stats(), b.stats());

        let nomatch = rule_msg("未知暗号", false);
        let oa = a.handle(&nomatch);
        let step = b.decide_message(&nomatch);
        let ob = apply_step_like_engine(&mut b, step, |_, _| Ok(Some(1)));
        assert_eq!(oa.label(), ob.label());
        assert_eq!(a.stats(), b.stats());
    }

    #[test]
    fn finish_live_ok_and_err_keep_counts_and_outcomes_consistent() {
        let mut rt = BotRuntime::with_source(rule_cfg(), RuleSource);
        let ok = rt.finish_step_live_ok(
            LiveReplyMeta {
                target: "wxid_demo".into(),
                text: "pong".into(),
                source: ReplySource::Exact,
                llm_ms: None,
                is_group: false,
                speaker: "小林".into(),
                user_text: "ping".into(),
            },
            Some(42),
        );
        assert!(matches!(ok, Outcome::Replied { seq: Some(42), ref text, .. } if text == "pong"));
        let failed =
            rt.finish_step_live_err("发送已暂停：合成护栏\n处理建议：wxlink doctor".into());
        assert!(matches!(failed, Outcome::Failed { ref reason } if reason.contains("处理建议")));
        assert_eq!(rt.stats().sent, 1);
        assert_eq!(rt.stats().failed, 1);
        assert_eq!(rt.stats().skipped, 0);
    }
}
