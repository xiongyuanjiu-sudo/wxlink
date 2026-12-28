//! 现代化 LLM 回复能力的离线集成测试（不联网、不碰微信、全部走 `SessionManager` 公开契约）。
//!
//! 覆盖参考 AstrBot / LangBot / MaiBot 落地的能力：
//! - 分段多气泡非阻塞逐条调度与停止截断、草稿单条合并与批准分片
//! - 主动插话概率 / 兴趣词 / 独立冷却与小时上限 / 被 @ 必回豁免
//! - `ignore_at_all`、`wake_prefixes` 前缀剥离与规则绕过
//! - 斜杠指令、管理员权限、长期记忆私群物理隔离、`/new` 短期上下文游标
//! - 正则规则模板变量优先级、输入/输出安全过滤、`<think>` 思考链剥离
//! - `follow_up_mode = "steer"` 插话合并、`ApprovedSegments` 已批准分段补发、Token 指标统计

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wxlink_ai::llm::ChatMessage;
use wxlink_ai::model::{
    CancelFlag, ChatModel, CompletionRequest, CompletionResponse, LlmError, TokenUsage,
};
use wxlink_assistant::llm_runner::LlmRunner;
use wxlink_assistant::mood_store::MoodStore;
use wxlink_assistant::reply_style::segments_for_approve;
use wxlink_assistant::session::{
    CandidateMode, Effect, HistorySource, ImageFetchRequest, InboundItem, LlmPurpose, SessionEvent,
    SessionKey, SessionManager,
};
use wxlink_assistant::BotConfig;
use wxlink_message::{MessageRow, WatchedMessage};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "wxlink-modern-llm-{tag}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).expect("创建测试临时目录");
        Self(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct MemHistory {
    rows: Mutex<HashMap<String, Vec<MessageRow>>>,
    images: Mutex<HashMap<String, String>>,
    image_calls: Mutex<Vec<String>>,
    fail_image_ids: Mutex<Vec<String>>,
}

impl MemHistory {
    fn put_image_row(&self, conv: &str, local_id: &str, ts: i64) {
        let mut r = make_row(local_id, false, "[图片]", ts);
        r.kind = "image".into();
        r.local_type = 3;
        self.rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(conv.to_string())
            .or_default()
            .push(r);
    }
}
impl HistorySource for MemHistory {
    fn read_history(
        &self,
        _account_id: &str,
        conversation_id: &str,
        limit: usize,
    ) -> Result<Vec<MessageRow>, String> {
        Ok(self
            .rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(conversation_id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .take(limit)
            .collect())
    }

    fn conversation_title(
        &self,
        _account_id: &str,
        conversation_id: &str,
        _is_group: bool,
    ) -> Option<String> {
        if conversation_id.ends_with("@chatroom") {
            Some("测试群".to_string())
        } else {
            Some("阿哲".to_string())
        }
    }

    fn read_image_data_url(&self, req: &ImageFetchRequest<'_>) -> Result<Option<String>, String> {
        self.image_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(req.row.local_id.clone());
        if self
            .fail_image_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&req.row.local_id)
        {
            return Err("模拟图片解密失败".to_string());
        }
        Ok(self
            .images
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&req.row.local_id)
            .cloned())
    }
}

fn make_row(local_id: &str, is_self: bool, text: &str, ts: i64) -> MessageRow {
    MessageRow {
        db: "message_0.db".to_string(),
        local_id: local_id.to_string(),
        sender_id: if is_self { "1".into() } else { "2".into() },
        sender_name: if is_self {
            "我".into()
        } else {
            "wxid_aze".into()
        },
        is_self,
        local_type: 1,
        create_time: ts,
        body: text.to_string(),
        group_sender: None,
        kind: "text".to_string(),
        text: text.to_string(),
        error: None,
        sender_display: if is_self {
            "我".into()
        } else {
            "阿哲".into()
        },
        sender_wxid: if is_self {
            String::new()
        } else {
            "wxid_aze".to_string()
        },
        quote_text: None,
    }
}

fn make_msg(
    conv: &str,
    local_id: &str,
    text: &str,
    is_group: bool,
    sender_wxid: &str,
    at_users: Vec<String>,
    create_time: i64,
) -> WatchedMessage {
    WatchedMessage {
        db: "message_0.db".to_string(),
        table: if conv.contains('@') || conv.starts_with("Msg_") {
            conv.to_string()
        } else {
            format!("Msg_{conv}")
        },
        local_id: local_id.to_string(),
        sender_id: "2".into(),
        is_self: false,
        local_type: 1,
        create_time,
        kind: "text".into(),
        text: text.to_string(),
        group_sender: if is_group {
            Some(sender_wxid.to_string())
        } else {
            None
        },
        sender_name: Some(
            if sender_wxid == "wxid_boss" {
                "老板"
            } else {
                "阿哲"
            }
            .into(),
        ),
        at_users,
        own_wxid: Some("wxid_self_bot".into()),
        sender_wxid: Some(sender_wxid.to_string()),
        quote_sender: None,
        quote_text: None,
        server_id: None,
        revoke_target_id: None,
    }
}

const BASE_UNIX: i64 = 1_800_000_000;

fn config_with(top_extra: &str, llm_extra: &str, tail_tables: &str) -> BotConfig {
    let group_default = if top_extra.contains("reply_in_group") {
        ""
    } else {
        "reply_in_group = false"
    };
    let toml = format!(
        r#"targets = ["wxid_a", "wxid_boss", "room1@chatroom"]
allow = ["wxid_a", "wxid_boss", "room1@chatroom"]
draft_mode = false
{group_default}
{top_extra}

[llm]
enabled = true
base_url = "http://127.0.0.1:9/v1"
api_key = "synthetic-offline-key"
model = "main-model"
system_prompt = ""
max_tokens = 200
temperature = 0.7
timeout_secs = 20
{llm_extra}

{tail_tables}
"#
    );
    BotConfig::parse(&toml).unwrap_or_else(|e| panic!("测试配置必须合法，报错：{e}\nTOML:\n{toml}"))
}

struct Rig {
    mgr: SessionManager,
    #[allow(dead_code)]
    #[allow(dead_code)]
    history: Arc<MemHistory>,
    _tmp: TempDir,
    t0: Instant,
}

impl Rig {
    fn new(cfg: BotConfig, live: bool) -> Self {
        Self::with_running(cfg, live, true)
    }

    fn with_running(cfg: BotConfig, live: bool, running: bool) -> Self {
        let tmp = TempDir::new("rig");
        let history = Arc::new(MemHistory {
            rows: Mutex::new(HashMap::new()),
            images: Mutex::new(HashMap::new()),
            image_calls: Mutex::new(Vec::new()),
            fail_image_ids: Mutex::new(Vec::new()),
        });
        let mood = MoodStore::open(tmp.0.join("bot-state.json"));
        let mgr = SessionManager::new(cfg, history.clone(), mood, running, live);
        Self {
            mgr,
            history,
            _tmp: tmp,
            t0: Instant::now(),
        }
    }

    fn now(&self, ms: u64) -> Instant {
        self.t0 + Duration::from_millis(ms)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_incoming(
        &mut self,
        conv: &str,
        local_id: &str,
        text: &str,
        is_group: bool,
        sender_wxid: &str,
        at_users: Vec<String>,
        ms: u64,
        unix_offset: i64,
    ) -> Vec<Effect> {
        let msg = make_msg(
            conv,
            local_id,
            text,
            is_group,
            sender_wxid,
            at_users,
            BASE_UNIX + unix_offset,
        );
        self.mgr.handle_event(SessionEvent::Incoming {
            item: InboundItem {
                session_key: SessionKey::new("acc_self", conv),
                msg,
                is_group,
            },
            now: self.now(ms),
            now_unix: BASE_UNIX + unix_offset,
        })
    }

    fn push_image(
        &mut self,
        conv: &str,
        local_id: &str,
        ms: u64,
        unix_offset: i64,
        is_group: bool,
    ) -> Vec<Effect> {
        self.history
            .put_image_row(conv, local_id, BASE_UNIX + unix_offset);
        self.history
            .images
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                local_id.to_string(),
                format!("data:image/jpeg;base64,IMG_{local_id}"),
            );
        let mut msg = make_msg(
            conv,
            local_id,
            "[图片]",
            is_group,
            "wxid_a",
            vec![],
            BASE_UNIX + unix_offset,
        );
        msg.kind = "image".into();
        msg.local_type = 3;
        self.mgr.handle_event(SessionEvent::Incoming {
            item: InboundItem {
                session_key: SessionKey::new("acc_self", conv),
                msg,
                is_group,
            },
            now: self.now(ms),
            now_unix: BASE_UNIX + unix_offset,
        })
    }

    fn tick(&mut self, ms: u64, unix_offset: i64) -> Vec<Effect> {
        self.mgr.handle_event(SessionEvent::Tick {
            now: self.now(ms),
            now_unix: BASE_UNIX + unix_offset,
        })
    }

    fn llm_done(&mut self, job_id: u64, text: &str, ms: u64, unix_offset: i64) -> Vec<Effect> {
        self.mgr.handle_event(SessionEvent::LlmFinished {
            job_id,
            result: Ok(CompletionResponse {
                text: text.to_string(),
                finish_reason: Some("stop".into()),
                tool_calls: Vec::new(),
                usage: None,
                elapsed_ms: 150,
                chunks: 3,
            }),
            now: self.now(ms),
            now_unix: BASE_UNIX + unix_offset,
        })
    }

    fn deliver_done(&mut self, job_id: u64, ok: bool, ms: u64) -> Vec<Effect> {
        self.mgr.handle_event(SessionEvent::DeliverFinished {
            job_id,
            result: if ok {
                Ok(wxlink_assistant::session::DeliverReceipt {
                    seq: Some(1000 + job_id),
                    draft_id: Some(job_id),
                })
            } else {
                Err("模拟发送失败".to_string())
            },
            now: self.now(ms),
            now_unix: BASE_UNIX,
        })
    }
}

fn delivers(effects: &[Effect]) -> Vec<(u64, String, String, CandidateMode)> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::DeliverCandidate {
                job_id,
                text,
                source_code,
                mode,
                ..
            } => Some((*job_id, text.clone(), source_code.clone(), *mode)),
            _ => None,
        })
        .collect()
}

fn reply_llm_jobs(effects: Vec<Effect>) -> Vec<(u64, CompletionRequest)> {
    effects
        .into_iter()
        .filter_map(|e| match e {
            Effect::CallLlm {
                job_id,
                purpose: LlmPurpose::Reply,
                request,
                ..
            } => Some((job_id, request)),
            _ => None,
        })
        .collect()
}

fn decisions(effects: &[Effect]) -> Vec<&wxlink_assistant::session::SessionDecision> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::EmitDecision(d) => Some(d),
            _ => None,
        })
        .collect()
}

fn all_message_text(req: &CompletionRequest) -> String {
    req.messages
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// 1. 配置解析 / 严格校验 / config_check 数组表支持
// ---------------------------------------------------------------------------

#[test]
fn full_modern_config_parses_and_config_check_accepts_array_tables() {
    let cfg = config_with(
        r#"admins = ["wxid_boss"]
command_prefix = "/"
wake_prefixes = ["ai"]
ignore_at_all = true
follow_up_mode = "steer"
persona = "甜妹"
[segmented_reply]
enable = true
interval_ms_min = 300
interval_ms_max = 600
[active_reply]
enable = true
probability = 0.2
[regex]
"周末.*约" = "周末好啊 {{sender}}"
[safety]
output_block_words = ["违禁"]
[personas."甜妹"]
persona_extra = "说话更甜一点""#,
        r#"top_p = 0.9
presence_penalty = 0.2
[[llm.fallback_models]]
model = "backup-model"
[[llm.fallback_models]]
model = "cross-provider-model"
base_url = "https://backup.example.com/v1"
api_key = "sk-backup-synthetic"
timeout_secs = 15
"#,
        "",
    );
    assert_eq!(cfg.llm.as_ref().unwrap().fallback_models.len(), 2);
    assert_eq!(cfg.llm.as_ref().unwrap().top_p, Some(0.9));
    assert_eq!(cfg.segmented_reply.interval_ms_min, 300);
    assert!(cfg.active_reply.enable);
    assert_eq!(cfg.regex.len(), 1);
    assert!(cfg.personas.contains_key("甜妹"));
    assert_eq!(cfg.persona.as_deref(), Some("甜妹"));
}

#[test]
fn misplaced_and_invalid_modern_fields_are_rejected() {
    // 顶层 follow_up_mode 误写进 [llm] 段必须被 config_check 文本扫描抓出来
    let misplaced = "targets = [\"a\"]\nallow = [\"a\"]\n[llm]\nenabled = false\nbase_url = \"http://x/v1\"\nsystem_prompt = \"\"\nfollow_up_mode = \"steer\"\n";
    let err = BotConfig::parse(misplaced).expect_err("误放段内必须拒绝");
    assert!(err.contains("follow_up_mode"), "{err}");

    let cases = [
        "targets=[\"a\"]\nallow=[\"a\"]\n[llm]\nenabled=true\nbase_url=\"http://x/v1\"\napi_key=\"k\"\nsystem_prompt=\"\"\ntop_p = 1.5",
        "targets=[\"a\"]\nallow=[\"a\"]\nfollow_up_mode=\"random\"\n[llm]\nenabled=true\nbase_url=\"http://x/v1\"\napi_key=\"k\"\nsystem_prompt=\"\"",
        "targets=[\"a\"]\nallow=[\"a\"]\ncommand_prefix=\"ab cd\"\n[llm]\nenabled=true\nbase_url=\"http://x/v1\"\napi_key=\"k\"\nsystem_prompt=\"\"",
        "targets=[\"a\"]\nallow=[\"a\"]\n[llm]\nenabled=true\nbase_url=\"http://x/v1\"\napi_key=\"k\"\nsystem_prompt=\"\"\n[segmented_reply]\nenable=true\nmax_segments=9",
        "targets=[\"a\"]\nallow=[\"a\"]\n[llm]\nenabled=true\nbase_url=\"http://x/v1\"\napi_key=\"k\"\nsystem_prompt=\"\"\n[segmented_reply]\ninterval_ms_min=900\ninterval_ms_max=200",
        "targets=[\"a\"]\nallow=[\"a\"]\n[llm]\nenabled=true\nbase_url=\"http://x/v1\"\napi_key=\"k\"\nsystem_prompt=\"\"\n[safety]\noutput_block_regex=[\"(\"]",
        "targets=[\"a\"]\nallow=[\"a\"]\n[llm]\nenabled=true\nbase_url=\"http://x/v1\"\napi_key=\"k\"\nsystem_prompt=\"\"\n[safety]\ninput_block_words=[\"\"]",
        "targets=[\"a\"]\nallow=[\"a\"]\n[llm]\nenabled=true\nbase_url=\"http://x/v1\"\napi_key=\"k\"\nsystem_prompt=\"\"\n[regex]\n\"(\"=\"x\"",
        "targets=[\"a\"]\nallow=[\"a\"]\npersona=\"幽灵\"\n[llm]\nenabled=true\nbase_url=\"http://x/v1\"\napi_key=\"k\"\nsystem_prompt=\"\"",
        "targets=[\"a\"]\nallow=[\"a\"]\n[llm]\nenabled=true\nbase_url=\"http://x/v1\"\napi_key=\"k\"\nsystem_prompt=\"\"\n[[llm.fallback_models]]\nmodel=\"\"",
    ];
    for (idx, src) in cases.iter().enumerate() {
        assert!(
            BotConfig::parse(src).is_err(),
            "第 {idx} 个非法配置未被拦截: {src}"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. 分段多气泡 Live 串行调度 / 停止截断 / 草稿合并
// ---------------------------------------------------------------------------

#[test]
fn segmented_live_serial_bubbles_nonblocking_and_one_turn_decision() {
    let cfg = config_with(
        "",
        "",
        "[segmented_reply]\nenable = true\ninterval_ms_min = 500\ninterval_ms_max = 500",
    );
    let mut rig = Rig::new(cfg, true);

    // 进连发窗口（默认 1.5s）
    assert!(rig
        .push_incoming("wxid_a", "1", "说三件事", false, "wxid_a", vec![], 0, 0)
        .is_empty());
    let jobs = reply_llm_jobs(rig.tick(1_600, 2));
    assert_eq!(jobs.len(), 1);
    let (job_id, req) = jobs.into_iter().next().unwrap();
    assert!(req.messages[0].content.contains("分段回复补充规则"));
    assert!(req.top_p.is_none());

    // 模型返回带 <think> 与 || 的 3 段回复 → 只先发出第 1 个气泡
    let e1 = rig.llm_done(
        job_id,
        "<think>内部思考不外发</think>第一句回应 || 第二句补充 || 第三句收尾",
        1_700,
        2,
    );
    let d1 = delivers(&e1);
    assert_eq!(d1.len(), 1, "{e1:?}");
    assert_eq!(d1[0].1, "第一句回应");
    assert_eq!(d1[0].2, "llm");
    assert_eq!(rig.mgr.stats().sent, 0, "分段未发完前不计 sent");

    // 分段进行中来了新消息：绝不能插队发出新回复或发起新 LLM 调用
    let during = rig.push_incoming("wxid_a", "2", "补充一句", false, "wxid_a", vec![], 1_800, 2);
    assert!(delivers(&during).is_empty());
    assert!(reply_llm_jobs(during).is_empty());
    // 没到回执时 tick 也不发
    assert!(delivers(&rig.tick(2_000, 2)).is_empty());

    // 第 1 个气泡回执成功 → 记录回声但不结束本轮；500ms 内 tick 不发第 2 段
    let after_b1 = rig.deliver_done(d1[0].0, true, 2_050);
    assert!(delivers(&after_b1).is_empty());
    assert!(decisions(&after_b1).is_empty());
    assert!(
        delivers(&rig.tick(2_400, 2)).is_empty(),
        "未到 500ms 间隔不能发下一条"
    );

    // 到点发第 2 个气泡（第 2 段文本带前缀剥除验证）
    let b2_effects = rig.tick(2_550, 3);
    let d2 = delivers(&b2_effects);
    assert_eq!(d2.len(), 1);
    assert_eq!(d2[0].1, "第二句补充");

    // 第 2 个回执 → 第 3 个气泡
    assert!(delivers(&rig.deliver_done(d2[0].0, true, 2_600)).is_empty());
    let d3 = delivers(&rig.tick(3_150, 3));
    assert_eq!(d3.len(), 1);
    assert_eq!(d3[0].1, "第三句收尾");

    // 最后一个气泡回执 → 只发一次完整 `replied` decision（reply 含三行），sent=1，judge 一次
    let end = rig.deliver_done(d3[0].0, true, 3_200);
    let ds = decisions(&end);
    assert_eq!(ds.len(), 1, "多气泡整轮只发一条 replied 决策: {end:?}");
    assert_eq!(ds[0].action, "replied");
    assert_eq!(
        ds[0].reply.as_deref(),
        Some("第一句回应\n第二句补充\n第三句收尾")
    );
    assert_eq!(rig.mgr.stats().sent, 1);
    assert_eq!(
        end.iter()
            .filter(|e| matches!(
                e,
                Effect::CallLlm {
                    purpose: LlmPurpose::MoodJudge { .. },
                    ..
                }
            ))
            .count(),
        1
    );

    let next_burst = rig.tick(3_300, 3);
    let mut combined = end.clone();
    combined.extend(next_burst);
    let next_llm = reply_llm_jobs(combined);
    assert_eq!(next_llm.len(), 1, "分段完成后应立即接着处理积压的新批次");
    assert!(all_message_text(&next_llm[0].1).contains("补充一句"));
}

#[test]
fn segmented_stop_cancels_remaining_bubbles() {
    let cfg = config_with(
        "",
        "",
        "[segmented_reply]\nenable = true\ninterval_ms_min = 400\ninterval_ms_max = 400",
    );
    let mut rig = Rig::new(cfg, true);
    rig.push_incoming("wxid_a", "1", "hi", false, "wxid_a", vec![], 0, 0);
    let (job_id, _) = reply_llm_jobs(rig.tick(1_600, 2)).remove(0);
    let d1 = delivers(&rig.llm_done(job_id, "第一段 || 第二段", 1_700, 2));
    assert_eq!(d1.len(), 1);
    assert!(delivers(&rig.deliver_done(d1[0].0, true, 1_800)).is_empty());

    // 用户在第 2 段还没发时点了停止 → 剩余段立即取消
    let stop = rig.mgr.handle_event(SessionEvent::SetRunning {
        running: false,
        live: None,
    });
    assert!(delivers(&stop).is_empty());
    assert!(
        delivers(&rig.tick(3_000, 3)).is_empty(),
        "停止后绝不能再冒出剩余气泡"
    );
}

#[test]
fn segmented_draft_produces_one_draft_and_approve_helper_splits() {
    let mut cfg = config_with(
        "",
        "",
        "[segmented_reply]\nenable = true\ninterval_ms_min = 100\ninterval_ms_max = 100",
    );
    cfg.draft_mode = true;
    let mut rig = Rig::new(cfg, true);
    rig.push_incoming("wxid_a", "1", "在吗", false, "wxid_a", vec![], 0, 0);
    let (job_id, _) = reply_llm_jobs(rig.tick(1_600, 2)).remove(0);
    let e = rig.llm_done(job_id, "在呢 || 怎么啦", 1_700, 2);
    let ds = delivers(&e);
    assert_eq!(ds.len(), 1, "草稿模式只产生一笔投递（一条草稿）");
    assert_eq!(ds[0].3, CandidateMode::Draft);
    assert_eq!(ds[0].1, "在呢\n怎么啦");

    let cfg2 = config_with(
        "",
        "",
        "[segmented_reply]\nenable = true\ninterval_ms_min = 100\ninterval_ms_max = 100",
    );
    let parts = segments_for_approve("在呢\n怎么啦", 500, &cfg2.segmented_reply);
    assert_eq!(parts, vec!["在呢".to_string(), "怎么啦".to_string()]);
}

// ---------------------------------------------------------------------------
// 3. 主动插话 / ignore_at_all / wake_prefixes
// ---------------------------------------------------------------------------

#[test]
fn active_reply_interest_cooldown_hourly_and_at_bypass() {
    let cfg = config_with(
        "reply_in_group = true\nreply_in_group_only_at = false",
        "",
        "[active_reply]\nenable = true\nprobability = 0.0\ninterest_probability = 1.0\ninterest_keywords = [\"露营\"]\ncooldown_secs = 30\nhourly_limit = 2",
    );
    let mut rig = Rig::new(cfg, true);
    rig.mgr.set_rng_seed(12345);

    // 普通闲聊 0% 概率 → 不调模型，skipped 决策说明概率未命中
    let e0 = rig.push_incoming(
        "room1@chatroom",
        "1",
        "今天天气不错",
        true,
        "wxid_a",
        vec![],
        0,
        0,
    );
    let s0 = rig.tick(1_600, 2);
    let _ = e0;
    assert!(reply_llm_jobs(s0.clone()).is_empty());
    let ds0 = decisions(&s0);
    assert!(ds0
        .iter()
        .any(|d| d.reason.as_deref().unwrap_or("").contains("概率未命中")));

    // 命中兴趣词（100%）→ 放行并调用模型
    rig.push_incoming(
        "room1@chatroom",
        "2",
        "周末去露营吗",
        true,
        "wxid_a",
        vec![],
        2_000,
        10,
    );
    let jobs = reply_llm_jobs(rig.tick(3_600, 12));
    assert_eq!(jobs.len(), 1, "兴趣词命中 100% 概率应主动接话");

    // 模拟投递成功或直接让本轮结束（直接发候选回执释放槽位）
    // 注意当前 active_delivery 尚未产生（还在等 LLM），先完成 LLM 再回执投递以释放槽位。
    let llm_reply = rig.llm_done(jobs[0].0, "走起啊", 3_700, 12);
    let d_first = delivers(&llm_reply);
    assert_eq!(d_first.len(), 1);
    rig.deliver_done(d_first[0].0, true, 3_800);

    // 兴趣词再次命中，但处于主动插话 30s 独立冷却内 → 拒绝主动插话（不调模型）
    rig.push_incoming(
        "room1@chatroom",
        "3",
        "露营装备买好了",
        true,
        "wxid_a",
        vec![],
        4_000,
        13,
    );
    let cool = rig.tick(5_600, 15);
    assert!(reply_llm_jobs(cool.clone()).is_empty());
    assert!(decisions(&cool).iter().any(|d| d
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("主动插话冷却")));

    // 但别人明确 @ 机器人时：即便概率是 0% 且冷却没结束，也必须正常回复
    rig.push_incoming(
        "room1@chatroom",
        "4",
        "你怎么看",
        true,
        "wxid_a",
        vec!["wxid_self_bot".into()],
        5_700,
        16,
    );
    let at_jobs = reply_llm_jobs(rig.tick(7_300, 17));
    assert_eq!(
        at_jobs.len(),
        1,
        "被 @ 是直接唤醒，不受主动插话概率与冷却限制"
    );

    // hourly_limit = 0 时任何主动插话都禁掉
    let mut cfg_zero = config_with(
        "reply_in_group = true\nreply_in_group_only_at = false",
        "",
        "[active_reply]\nenable = true\nprobability = 1.0\nhourly_limit = 0",
    );
    cfg_zero.draft_mode = false;
    let mut rig2 = Rig::new(cfg_zero, true);
    rig2.push_incoming("room1@chatroom", "1", "闲聊", true, "wxid_a", vec![], 0, 0);
    let z = rig2.tick(1_600, 2);
    assert!(reply_llm_jobs(z.clone()).is_empty());
    assert!(decisions(&z)
        .iter()
        .any(|d| d.reason.as_deref().unwrap_or("").contains("每小时上限")));
}

#[test]
fn ignore_at_all_and_wake_prefix_gates() {
    // @所有人 在 ignore_at_all = true 下不算唤醒
    let cfg = config_with(
        "reply_in_group = true\nreply_in_group_only_at = true\nignore_at_all = true",
        "",
        "",
    );
    let mut rig = Rig::new(cfg, true);
    let skip_all = rig.push_incoming(
        "room1@chatroom",
        "1",
        "@所有人 开会",
        true,
        "wxid_a",
        vec!["notify@all".into()],
        0,
        0,
    );
    assert!(delivers(&skip_all).is_empty());
    assert!(reply_llm_jobs(skip_all.clone()).is_empty());
    assert!(decisions(&skip_all).iter().any(|d| d
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("仅回复 @我")));

    // wake_prefixes 开启：无前缀普通聊天跳过，有前缀剥掉前缀送模型，精确关键词规则照常绕过前缀
    let cfg_w = config_with("", "", "").with_wake_prefix("ai");
    let mut rig2 = Rig::new(cfg_w, true);
    let w1 = rig2.push_incoming("wxid_a", "1", "今天好热", false, "wxid_a", vec![], 0, 0);
    assert!(reply_llm_jobs(w1.clone()).is_empty());
    assert!(decisions(&w1)
        .iter()
        .any(|d| d.reason.as_deref().unwrap_or("").contains("唤醒前缀")));
    assert!(delivers(&rig2.tick(1_600, 2)).is_empty());

    rig2.push_incoming(
        "wxid_a",
        "2",
        "ai 今天好热怎么办",
        false,
        "wxid_a",
        vec![],
        2_000,
        10,
    );
    let jobs = reply_llm_jobs(rig2.tick(3_600, 12));
    assert_eq!(jobs.len(), 1);
    let last_user = jobs[0].1.messages.last().unwrap();
    assert!(last_user.content.contains("今天好热怎么办"));
    assert!(!last_user.content.contains("ai 今天好热怎么办"));
}

trait TestWakeExt {
    fn with_wake_prefix(self, prefix: &str) -> Self;
}
impl TestWakeExt for BotConfig {
    fn with_wake_prefix(mut self, prefix: &str) -> Self {
        self.wake_prefixes = vec![prefix.to_string()];
        self
    }
}

// ---------------------------------------------------------------------------
// 4. 指令 / 权限 / 长期记忆隔离 / /new / 正则规则 / 安全过滤 / steer / 审批补发
// ---------------------------------------------------------------------------

impl Rig {
    /// 推进状态机直到某条投递文本满足谓词并返回它（同时把非目标投递回执掉，清出投递槽）。
    /// 同时若有未完成的模型回复任务则自动完成并回执其投递，避免测试死等。
    /// 模拟完整宿主事件循环：把 `initial` 里的投递与模型任务全部执行并回执，推进到状态机完全静止，
    /// 返回本次泵期间发出的所有投递文本（结束时投递槽与模型槽均为空，绝不残留半回执状态）。
    fn pump_until_idle(&mut self, initial: Vec<Effect>, start_ms: u64) -> Vec<String> {
        let mut queue: VecDeque<Effect> = initial.into();
        let mut delivered_texts = Vec::new();
        for step in 0..300u64 {
            let now_ms = start_ms + step * 25;
            let mut did_work = false;
            while let Some(e) = queue.pop_front() {
                match e {
                    Effect::DeliverCandidate { text, job_id, .. } => {
                        delivered_texts.push(text);
                        let out = self.deliver_done(job_id, true, now_ms);
                        queue.extend(out);
                        did_work = true;
                    }
                    Effect::CallLlm { job_id, .. } => {
                        let out = self.llm_done(job_id, "模拟回复内容", now_ms, 500 + step as i64);
                        queue.extend(out);
                        did_work = true;
                    }
                    _ => {}
                }
            }
            if !did_work && queue.is_empty() {
                let out = self.tick(now_ms, 500 + step as i64);
                queue.extend(out);
            }
        }
        delivered_texts
    }
}

#[test]
fn command_help_sid_admin_model_and_memory_scope() {
    let cfg = config_with(
        "admins = [\"wxid_boss\"]",
        "[[llm.fallback_models]]\nmodel = \"backup-model\"",
        "",
    );
    // 注意：`[[llm.fallback_models]]` 写在 llm_extra 末尾后再接 tail_tables 时必须换段，此处 tail 为空合法。
    let mut rig = Rig::new(cfg, true);

    // 1) 普通成员 /help 不列管理员专属写指令，且立即投递（source_code = command）无需 tick 等待
    let help_eff = rig.push_incoming("wxid_a", "1", "/help", false, "wxid_a", vec![], 0, 0);
    let hd = delivers(&help_eff);
    assert_eq!(hd.len(), 1);
    assert_eq!(hd[0].2, "command");
    assert!(hd[0].1.contains("/help"));
    assert!(
        !hd[0].1.contains("memory add"),
        "非管理员不应看到管理员指令: {}",
        hd[0].1
    );
    assert!(reply_llm_jobs(help_eff).is_empty());

    // 2) 投递槽忙时第二条指令排队而不覆盖第一条；回执后自动发出排队指令
    let sid_eff = rig.push_incoming("wxid_a", "2", "/sid", false, "wxid_a", vec![], 10, 0);
    assert!(
        delivers(&sid_eff).is_empty(),
        "投递槽被 /help 占用时 /sid 排队"
    );
    let next_after_help = rig.deliver_done(hd[0].0, true, 50);
    let sid_d = delivers(&next_after_help);
    assert_eq!(sid_d.len(), 1);
    assert!(sid_d[0].1.contains("wxid_a"));
    assert!(sid_d[0].1.contains("普通成员"));
    rig.deliver_done(sid_d[0].0, true, 60);

    // 3) 非管理员尝试 /model 2 → 拒绝文本，模型不变
    let m_non = rig.push_incoming("wxid_a", "3", "/model 2", false, "wxid_a", vec![], 70, 0);
    let md_non = delivers(&m_non);
    assert_eq!(md_non.len(), 1);
    assert!(md_non[0].1.contains("仅限管理员"));
    rig.deliver_done(md_non[0].0, true, 80);

    // 4) 管理员 /model 2 → 切换本会话模型到 fallback-model，下一条普通 LLM 请求带新模型名
    let m_adm = rig.push_incoming(
        "wxid_boss",
        "4",
        "/model 2",
        false,
        "wxid_boss",
        vec![],
        90,
        0,
    );
    let md_adm = delivers(&m_adm);
    assert!(md_adm[0].1.contains("backup-model"), "{}", md_adm[0].1);
    rig.deliver_done(md_adm[0].0, true, 100);

    rig.push_incoming(
        "wxid_boss",
        "5",
        "换个脑子回答我",
        false,
        "wxid_boss",
        vec![],
        120,
        0,
    );
    let jobs = reply_llm_jobs(rig.tick(1_720, 2));
    assert_eq!(jobs.len(), 1);
    assert!(all_message_text(&jobs[0].1).contains("换个脑子回答我"));
    assert_eq!(jobs[0].1.model, "backup-model");

    // 完成并回执上面「换个脑子回答我」产生的普通 LLM 回复，让会话回到干净空闲状态
    let ld = rig.llm_done(jobs[0].0, "备用模型答复", 1800, 3);
    let settled_prev = rig.pump_until_idle(ld, 1_850);
    assert!(settled_prev.iter().any(|t| t == "备用模型答复"));

    // 5) 非管理员（即使目标是管理员的私聊会话）发送者 wxid 不是 admin 也不能改记忆
    let e_non = rig.push_incoming(
        "wxid_boss",
        "6",
        "/memory add 冒充老板塞的假记忆",
        false,
        "wxid_a",
        vec![],
        2000,
        5,
    );
    let texts_non = rig.pump_until_idle(e_non, 2100);
    assert!(
        texts_non.iter().any(|t| t.contains("仅限管理员")),
        "{texts_non:?}"
    );

    // 管理员本人 /memory add 成功
    let in7 = rig.push_incoming(
        "wxid_boss",
        "7",
        "/memory add 对方喜欢爬山",
        false,
        "wxid_boss",
        vec![],
        2200,
        6,
    );
    let texts_add = rig.pump_until_idle(in7, 2300);
    assert!(
        texts_add
            .iter()
            .any(|t| t.contains("已记住（当前共 1 条长期记忆）")),
        "{texts_add:?}"
    );

    // 群聊里查 /memory：绝不能看到私聊 `wxid_boss` 的记忆（物理隔离）
    let gq1 = rig.push_incoming(
        "room1@chatroom",
        "8",
        "/memory",
        true,
        "wxid_boss",
        vec![],
        4000,
        20,
    );
    let group_mem_texts = rig.pump_until_idle(gq1, 4100);
    let group_mem_text = group_mem_texts
        .iter()
        .find(|t| t.contains("当前会话还没有长期记忆"))
        .expect("群 /memory 应给出空记忆提示");
    assert!(
        !group_mem_text.contains("喜欢爬山"),
        "群记忆绝不能泄露私聊记忆！实际：{group_mem_text}"
    );

    // 群作用域自己存一条群记忆再查，只看到自己的群记忆
    let gq2 = rig.push_incoming(
        "room1@chatroom",
        "9",
        "/memory add 群里周五晚上固定开黑",
        true,
        "wxid_boss",
        vec![],
        4200,
        22,
    );
    rig.pump_until_idle(gq2, 4300);
    let gq3 = rig.push_incoming(
        "room1@chatroom",
        "10",
        "/memory",
        true,
        "wxid_boss",
        vec![],
        4400,
        24,
    );
    let glist_texts = rig.pump_until_idle(gq3, 4500);
    let glist = glist_texts
        .iter()
        .find(|t| t.contains("群里周五晚上固定开黑"))
        .expect("群记忆列表应包含刚添加的群记忆");
    assert!(
        !glist.contains("喜欢爬山"),
        "群记忆列表只含群作用域记忆：{glist}"
    );
}

#[test]
fn command_persona_switch_and_new_context_cursor_and_inflight_cancel() {
    let cfg = config_with(
        "admins = [\"wxid_boss\"]",
        "",
        "[personas.\"甜妹\"]\nsystem_prompt = \"你是甜妹测试角色甜小七\"\npersona_extra = \"语气温柔\"",
    );
    let mut rig = Rig::new(cfg, true);

    // 先预置两条历史背景（一条很久前、一条刚过 /new 之前）与一条长期记忆
    rig.mgr
        .mood_store_mut()
        .add_fact("wxid_a", "对方对芒果过敏")
        .expect("预置长期记忆");
    {
        // 写入合成历史到 history
        // 这里直接通过 MemHistory 内部 rows 注入：
    }
    rig.history
        .rows
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            "wxid_a".to_string(),
            vec![make_row(
                "old1",
                false,
                "很久以前的恐龙灭绝话题",
                BASE_UNIX - 100,
            )],
        );

    // /persona 甜妹 → 下条普通消息 LLM system 含甜小七
    let p_eff = rig.push_incoming(
        "wxid_a",
        "p1",
        "/persona 甜妹",
        false,
        "wxid_a",
        vec![],
        0,
        0,
    );
    let pd = delivers(&p_eff);
    assert_eq!(pd.len(), 1);
    assert!(pd[0].1.contains("甜妹"));
    rig.deliver_done(pd[0].0, true, 50);

    rig.push_incoming("wxid_a", "m1", "打个招呼", false, "wxid_a", vec![], 100, 1);
    let jobs1 = reply_llm_jobs(rig.tick(1_700, 2));
    assert_eq!(jobs1.len(), 1);
    assert!(
        jobs1[0].1.messages[0].content.contains("甜小七"),
        "切换后人设应立即进入 system prompt"
    );

    // 模型还在生成时执行 `/new` → 发出 CancelLlm，且长期记忆保留
    let new_eff = rig.push_incoming("wxid_a", "n1", "/new", false, "wxid_a", vec![], 1_800, 10);
    let cancels: Vec<u64> = new_eff
        .iter()
        .filter_map(|e| match e {
            Effect::CancelLlm { job_id } => Some(*job_id),
            _ => None,
        })
        .collect();
    assert!(
        cancels.contains(&jobs1[0].0),
        "/new 必须取消在飞模型任务: {new_eff:?}"
    );
    // 完成 /new 自己的投递
    let nd = delivers(&new_eff);
    if !nd.is_empty() {
        rig.deliver_done(nd[0].0, true, 1_850);
    } else {
        // 若排在槽后，推进 tick 收指令回复
        let t = rig.tick(1_900, 10);
        if let Some(d) = delivers(&t).first() {
            rig.deliver_done(d.0, true, 1_950);
        }
    }

    // /new 后第一条新消息在 `BASE_UNIX + 20` 秒 → 背景里 `BASE_UNIX - 100` 的旧恐龙话题不得再出现
    rig.push_incoming(
        "wxid_a",
        "m2",
        "重新聊点别的",
        false,
        "wxid_a",
        vec![],
        2_000,
        20,
    );
    let jobs2 = reply_llm_jobs(rig.tick(3_600, 22));
    assert_eq!(
        jobs2.len(),
        1,
        "取消 /new 前的在飞任务后，新消息必须能立即开启新模型请求"
    );
    let joined = all_message_text(&jobs2[0].1);
    assert!(
        !joined.contains("恐龙灭绝"),
        "/new 后旧短期背景不应再进上下文: {joined}"
    );
    assert!(joined.contains("重新聊点别的"));
    // 长期记忆仍在（并未被 /new 抹掉）
    let (facts, _) = rig.mgr.mood_store().facts_and_nickname(
        &wxlink_assistant::mood_store::MemoryScope::private("acc_self", "wxid_a"),
    );
    assert!(
        facts.iter().any(|f| f.contains("芒果过敏")),
        "/new 不应清除长期记忆"
    );
}

#[test]
fn commands_never_bypass_allow_and_group_unknown_slash_silent() {
    let mut cfg = config_with("", "", "");
    cfg.targets = vec!["wxid_not_allowed".into(), "room1@chatroom".into()];
    cfg.allow = vec!["wxid_a".into()]; // wxid_not_allowed 不在 allow
    let mut rig = Rig::new(cfg, true);

    let eff = rig.push_incoming(
        "wxid_not_allowed",
        "1",
        "/help",
        false,
        "wxid_not_allowed",
        vec![],
        0,
        0,
    );
    assert!(
        delivers(&eff).is_empty(),
        "不在 allow 白名单的目标绝不能收到 /help 回复"
    );
    assert!(decisions(&eff).iter().any(|d| d.action == "skipped"));

    // 群未开群聊回复时 `/help` 在 allow 内仍可响应（方便管理员排查），但群里陌生人发未知 `/xxx` 静默忽略
    let mut cfg2 = config_with("reply_in_group = true", "", "");
    cfg2.allow = vec!["room1@chatroom".into()];
    let mut rig2 = Rig::new(cfg2, true);
    let unknown = rig2.push_incoming(
        "room1@chatroom",
        "2",
        "/foobar",
        true,
        "wxid_a",
        vec![],
        0,
        0,
    );
    assert!(
        delivers(&unknown).is_empty(),
        "群里非管理员未知指令必须静默不刷屏"
    );
}

#[test]
fn regex_template_rules_and_safety_and_think_strip() {
    let cfg = config_with(
        "",
        "",
        "[regex]\n'^(\\d+)点开会$' = '{{sender}}收到{{1}}点的会'",
    );
    let mut rig = Rig::new(cfg, true);
    rig.push_incoming("wxid_a", "1", "3点开会", false, "wxid_a", vec![], 0, 0);
    let e = rig.tick(1_600, 2);
    let ds = delivers(&e);
    assert_eq!(ds.len(), 1);
    assert_eq!(ds[0].2, "regex");
    assert_eq!(ds[0].1, "阿哲收到3点的会");

    // 安全过滤：入站屏蔽词不触发；出站拦截词拦截模型输出并产生 skipped（不发也不入草稿）
    let cfg_s = config_with(
        "",
        "",
        "[safety]\ninput_block_words = [\"敏感话题X\"]\noutput_block_words = [\"绝对违禁词\"]",
    );
    let mut rig_s = Rig::new(cfg_s, true);
    let in_block = rig_s.push_incoming(
        "wxid_a",
        "1",
        "我们聊聊敏感话题X吧",
        false,
        "wxid_a",
        vec![],
        0,
        0,
    );
    assert!(reply_llm_jobs(in_block.clone()).is_empty());
    assert!(delivers(&in_block).is_empty());
    assert!(decisions(&in_block).iter().any(|d| d
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("入站屏蔽词")));
    let s_in = rig_s.tick(1_600, 2);
    assert!(delivers(&s_in).is_empty());

    rig_s.push_incoming(
        "wxid_a",
        "2",
        "正常问个问题",
        false,
        "wxid_a",
        vec![],
        2_000,
        10,
    );
    let (jid, _) = reply_llm_jobs(rig_s.tick(3_600, 12)).remove(0);
    let out_eff = rig_s.llm_done(jid, "包含绝对违禁词的回答", 3_700, 12);
    assert!(
        delivers(&out_eff).is_empty(),
        "命中出站拦截词的回复绝不能下发投递"
    );
    assert!(decisions(&out_eff).iter().any(
        |d| d.action == "skipped" && d.reason.as_deref().unwrap_or("").contains("内容安全过滤")
    ));

    // 未开启分段时也会剥 <think> 思考块
    rig_s.push_incoming(
        "wxid_a",
        "3",
        "再问一个",
        false,
        "wxid_a",
        vec![],
        4_000,
        20,
    );
    let (jid2, _) = reply_llm_jobs(rig_s.tick(5_600, 22)).remove(0);
    let clean_eff = rig_s.llm_done(
        jid2,
        "<think>先思考一下这个问题</think>这是干净的回答",
        5_700,
        22,
    );
    let cd = delivers(&clean_eff);
    assert_eq!(cd.len(), 1);
    assert_eq!(cd[0].1, "这是干净的回答");
}

#[test]
fn follow_up_steer_cancels_inflight_and_merges_batches() {
    let cfg = config_with("follow_up_mode = \"steer\"", "", "");
    let mut rig = Rig::new(cfg, true);
    rig.push_incoming(
        "wxid_a",
        "1",
        "帮我查一下明天去上海的票",
        false,
        "wxid_a",
        vec![],
        0,
        0,
    );
    let jobs1 = reply_llm_jobs(rig.tick(1_600, 2));
    assert_eq!(jobs1.len(), 1);

    // 模型还没答完，用户补充「算了改成去杭州」→ steer 立即取消 job1
    let e2 = rig.push_incoming(
        "wxid_a",
        "2",
        "算了改成去杭州",
        false,
        "wxid_a",
        vec![],
        1_700,
        2,
    );
    let cancel_ids: Vec<u64> = e2
        .iter()
        .filter_map(|e| match e {
            Effect::CancelLlm { job_id } => Some(*job_id),
            _ => None,
        })
        .collect();
    assert_eq!(cancel_ids, vec![jobs1[0].0]);

    // 300ms steer 合并小窗口后触发新模型请求，且两条消息都在本轮消息里
    let jobs2 = reply_llm_jobs(rig.tick(2_050, 2));
    assert_eq!(jobs2.len(), 1);
    let batch_text = all_message_text(&jobs2[0].1);
    assert!(
        batch_text.contains("去上海的票"),
        "steer 必须把原问题保留: {batch_text}"
    );
    assert!(
        batch_text.contains("改成去杭州"),
        "steer 必须并入新补充: {batch_text}"
    );

    // 旧 job1 迟到回执直接丢弃（不触发投递、不计失败）
    let late = rig.llm_done(jobs1[0].0, "旧答案不应出现", 2_100, 2);
    assert!(delivers(&late).is_empty());
    assert_eq!(rig.mgr.stats().failed, 0);
}

#[test]
fn approved_segments_pump_works_nonblocking_even_when_stopped() {
    let cfg = config_with(
        "",
        "",
        "[segmented_reply]\ninterval_ms_min = 300\ninterval_ms_max = 300",
    );
    // bot 处于停止态：用户手动批准一条分段草稿，后续气泡也必须照常补发
    let mut rig = Rig::with_running(cfg, true, false);
    let skey = SessionKey::new("acc_self", "wxid_a");
    let first = rig.mgr.handle_event(SessionEvent::ApprovedSegments {
        session_key: skey,
        target: "wxid_a".to_string(),
        source_code: "llm".into(),
        segments: vec!["第二段气泡".into(), "第三段气泡".into()],
        is_group: false,
        now: rig.now(0),
    });
    let d1 = delivers(&first);
    assert_eq!(d1.len(), 1);
    assert_eq!(d1[0].1, "第二段气泡");

    assert!(
        delivers(&rig.mgr.handle_event(SessionEvent::DeliverFinished {
            job_id: d1[0].0,
            result: Ok(wxlink_assistant::session::DeliverReceipt {
                seq: Some(77),
                draft_id: None,
            }),
            now: rig.now(50),
            now_unix: BASE_UNIX,
        }))
        .is_empty()
    );
    assert!(delivers(&rig.tick(200, 0)).is_empty());
    let d2 = delivers(&rig.tick(360, 0));
    assert_eq!(d2.len(), 1);
    assert_eq!(d2[0].1, "第三段气泡");
}

// ---------------------------------------------------------------------------
// 多模态图片理解集成测试
// ---------------------------------------------------------------------------

#[test]
fn multimodal_images_trigger_with_numbering_and_cap() {
    let cfg = config_with(
        "",
        "",
        "[multimodal]\nenable = true\nmax_images_per_turn = 2\nmax_image_edge = 1024\njpeg_quality = 75",
    );
    let mut rig = Rig::new(cfg, true);
    rig.push_image("wxid_a", "101", 0, 0, false);
    rig.push_image("wxid_a", "102", 50, 0, false);
    rig.push_image("wxid_a", "103", 100, 0, false);

    let jobs = reply_llm_jobs(rig.tick(1_600, 2));
    assert_eq!(jobs.len(), 1, "连发 3 张图合并成一次模型调用");
    let req = &jobs[0].1;
    assert!(req.strip_images_on_reject, "默认开启拒图纯文本降级");
    let last_user = req
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .unwrap();
    assert_eq!(last_user.images.len(), 2, "最多只带 2 张图像素");
    assert_eq!(last_user.images[0], "data:image/jpeg;base64,IMG_101");
    assert_eq!(last_user.images[1], "data:image/jpeg;base64,IMG_102");
    assert!(
        last_user.content.contains("第 1 张图"),
        "{}",
        last_user.content
    );
    assert!(last_user.content.contains("第 2 张图"));
    assert!(
        last_user.content.contains("本次未附上像素"),
        "{}",
        last_user.content
    );

    // 预算估算仍按文本且 `ContextPlanStats` 有效；序列化请求确认 OpenAI vision content 数组
    let v = serde_json::to_value(last_user).unwrap();
    assert!(
        v["content"].is_array(),
        "带图 user 消息必须序列化为 content 数组"
    );

    // 只读取了前 2 张图像素，第 3 张没白读
    assert_eq!(
        rig.history
            .image_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len(),
        2
    );
}

#[test]
fn multimodal_gates_trigger_switch_recent_images_and_partial_failure() {
    // 1) 默认关闭：图片不触发且绝不读像素
    let mut rig_off = Rig::new(config_with("", "", ""), true);
    let skip = rig_off.push_image("wxid_a", "201", 0, 0, false);
    assert!(decisions(&skip).iter().any(|d| d.action == "skipped"));
    assert!(rig_off.history.image_calls.lock().unwrap().is_empty());

    // 2) `trigger_on_image = false` + `include_recent_images = true`：发图本身不回，随后文字追问能带上刚才那张图！
    let cfg_q = config_with(
        "",
        "",
        "[multimodal]\nenable = true\ntrigger_on_image = false\ninclude_recent_images = true\nmax_images_per_turn = 2",
    );
    let mut rig_q = Rig::new(cfg_q, true);
    rig_q.push_image("wxid_a", "301", 0, 0, false);
    let no_trig = rig_q.tick(1_600, 2);
    assert!(
        reply_llm_jobs(no_trig).is_empty(),
        "trigger_on_image=false 时纯发图不触发回复"
    );
    assert!(rig_q.history.image_calls.lock().unwrap().is_empty());

    rig_q.push_incoming(
        "wxid_a",
        "t1",
        "我刚发那张图里是什么",
        false,
        "wxid_a",
        vec![],
        1_700,
        3,
    );
    let jobs_q = reply_llm_jobs(rig_q.tick(3_300, 4));
    assert_eq!(jobs_q.len(), 1, "文字追问图片时应触发模型");
    let lu = jobs_q[0]
        .1
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .unwrap();
    assert_eq!(
        lu.images,
        vec!["data:image/jpeg;base64,IMG_301".to_string()],
        "文字追问应带上最近背景里的图片"
    );

    // 3) 部分图片读取失败不阻塞整轮回复
    let mut rig_p = Rig::new(
        config_with(
            "",
            "",
            "[multimodal]\nenable = true\nmax_images_per_turn = 3",
        ),
        true,
    );
    rig_p
        .history
        .fail_image_ids
        .lock()
        .unwrap()
        .push("401".into());
    rig_p.push_image("wxid_a", "401", 0, 0, false);
    rig_p.push_image("wxid_a", "402", 30, 0, false);
    let jobs_p = reply_llm_jobs(rig_p.tick(1_600, 2));
    assert_eq!(jobs_p.len(), 1);
    let lu_p = jobs_p[0]
        .1
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .unwrap();
    assert_eq!(
        lu_p.images,
        vec!["data:image/jpeg;base64,IMG_402".to_string()],
        "坏图跳过、好图照带，不整轮装死"
    );

    // 4) 规则优先：命中本地规则时不浪费读图/调模型（图片不单独触发，作为背景供文字提问参考）
    let mut cfg_r = config_with(
        "",
        "",
        "[multimodal]\nenable = true\ntrigger_on_image = false\ninclude_recent_images = true",
    );
    cfg_r
        .keywords
        .insert("ping".to_string(), "pong".to_string());
    let mut rig_r = Rig::new(cfg_r, true);
    rig_r.push_image("wxid_a", "501", 0, 0, false);
    rig_r.push_incoming("wxid_a", "t2", "ping", false, "wxid_a", vec![], 200, 1);
    let eff_r = rig_r.tick(1_800, 2);
    assert!(delivers(&eff_r).iter().any(|d| d.1 == "pong"));
    assert!(reply_llm_jobs(eff_r).is_empty());
    assert!(
        rig_r.history.image_calls.lock().unwrap().is_empty(),
        "命中规则直接秒回，绝不读图"
    );

    // 5) 群聊门禁高于多模态：`reply_in_group = false` 时群里的图片照样不触发
    let cfg_g = config_with("reply_in_group = false", "", "[multimodal]\nenable = true");
    let mut rig_g = Rig::new(cfg_g, true);
    let ge = rig_g.push_image("room1@chatroom", "601", 0, 0, true);
    assert!(delivers(&ge).is_empty());
    assert!(decisions(&ge).iter().any(|d| d
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("群聊未开启自动回复")));
    assert!(rig_g.history.image_calls.lock().unwrap().is_empty());

    // 6) 唤醒前缀开启时图片消息豁免前缀检查
    let cfg_w = config_with(
        "wake_prefixes = [\"ai\"]",
        "",
        "[multimodal]\nenable = true",
    );
    let mut rig_w = Rig::new(cfg_w, true);
    rig_w.push_image("wxid_a", "701", 0, 0, false);
    let jobs_w = reply_llm_jobs(rig_w.tick(1_600, 2));
    assert_eq!(
        jobs_w.len(),
        1,
        "图片本身无法带文字前缀，应豁免 wake_prefixes"
    );
}

#[test]
fn multimodal_missing_pixels_prompt_does_not_claim_images_attached() {
    // 宿主读图返回 Ok(None)（图片未下载/密钥未就绪或端口未实现）时：
    // 提示词绝不能声称像素已附上，且必须明确告知模型看不到画面、不要编造。
    let cfg = config_with(
        "",
        "",
        "[multimodal]\nenable = true\nmax_images_per_turn = 2",
    );
    let mut rig = Rig::new(cfg, true);
    rig.push_image("wxid_a", "801", 0, 0, false);
    rig.history
        .images
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove("801");
    let jobs = reply_llm_jobs(rig.tick(1_600, 2));
    assert_eq!(jobs.len(), 1);
    let lu = jobs[0]
        .1
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .unwrap();
    assert!(lu.images.is_empty(), "读图 Ok(None) 时不得携带图片像素");
    assert!(!lu.content.contains("像素已真实附在"), "{}", lu.content);
    assert!(lu.content.contains("本次未附上像素"), "{}", lu.content);
    assert!(lu.content.contains("请勿编造画面内容"), "{}", lu.content);
}

#[test]
fn multimodal_config_bounds_and_section_name_validated() {
    assert!(BotConfig::parse(&config_toml_with_mm("max_images_per_turn = 0")).is_err());
    assert!(BotConfig::parse(&config_toml_with_mm("max_images_per_turn = 5")).is_err());
    assert!(BotConfig::parse(&config_toml_with_mm("max_image_edge = 100")).is_err());
    assert!(BotConfig::parse(&config_toml_with_mm("jpeg_quality = 20")).is_err());
    let ok = BotConfig::parse(&config_toml_with_mm(
        "enable = true\nmax_images_per_turn = 4\nmax_image_edge = 1568\njpeg_quality = 85",
    ));
    assert!(ok.is_ok(), "{ok:?}");
}

fn config_toml_with_mm(mm: &str) -> String {
    format!(
        "targets=[\"a\"]\nallow=[\"a\"]\n[llm]\nenabled=true\nbase_url=\"http://x/v1\"\napi_key=\"k\"\nsystem_prompt=\"\"\n[multimodal]\n{mm}\n"
    )
}

#[test]
fn steer_window_is_not_postponed_by_later_incoming_message() {
    let cfg = config_with("follow_up_mode = \"steer\"", "", "");
    let mut rig = Rig::new(cfg, true);
    rig.push_incoming("wxid_a", "1", "原问题", false, "wxid_a", vec![], 0, 0);
    let jobs1 = reply_llm_jobs(rig.tick(1_600, 2));
    assert_eq!(jobs1.len(), 1);

    // 1700ms 触发 steer → 期望合并窗口在 2000ms 到期
    let e_b = rig.push_incoming("wxid_a", "2", "补充 B", false, "wxid_a", vec![], 1_700, 2);
    assert!(e_b.iter().any(|e| matches!(e, Effect::CancelLlm { .. })));
    // 1800ms 又来一条普通补充 C：普通窗口 1500ms 会到 3300ms，但绝不能把 steer 的 2000ms 往后推迟
    rig.push_incoming("wxid_a", "3", "补充 C", false, "wxid_a", vec![], 1_800, 2);

    assert!(
        reply_llm_jobs(rig.tick(1_950, 2)).is_empty(),
        "2000ms 前不应提前触发"
    );
    let jobs2 = reply_llm_jobs(rig.tick(2_020, 2));
    assert_eq!(
        jobs2.len(),
        1,
        "steer 的 300ms 窗口必须按时（2000ms 左右）触发而不是被推迟到 3300ms"
    );
    let txt = all_message_text(&jobs2[0].1);
    assert!(txt.contains("原问题") && txt.contains("补充 B") && txt.contains("补充 C"));
}

// ---------------------------------------------------------------------------
// 6. GUI 截图富配置夹具与后端严格校验交叉核对（防表单键名与后端 serde 分叉）
// ---------------------------------------------------------------------------

#[test]
fn gui_demo_modern_fixture_passes_strict_backend_parse() {
    let src = include_str!("../../wxlink-gui/src/demo.rs");
    let after = src
        .split("const DEMO_CONFIG_MODERN: &str = r##\"")
        .nth(1)
        .expect("demo.rs 应有 DEMO_CONFIG_MODERN 常量");
    let toml_text = after.split("\"##;").next().expect("原始字符串闭合标记");
    // 截图夹具用 ${ENV} 演示环境变量写法；测试不设置全局环境变量，替换为合成明文 key 验证结构。
    let toml_text = toml_text
        .replace("${DEEPSEEK_API_KEY}", "synthetic-demo-main-key")
        .replace("${QWEN_API_KEY}", "synthetic-demo-fb-key");
    let cfg = BotConfig::parse(&toml_text)
        .unwrap_or_else(|e| panic!("GUI 富配置样本未通过后端严格校验：{e}\n{toml_text}"));
    assert_eq!(cfg.llm.as_ref().unwrap().fallback_models.len(), 2);
    assert_eq!(cfg.personas.len(), 2);
    assert!(cfg.segmented_reply.enable);
    assert!(cfg.active_reply.enable);
    assert!(
        cfg.multimodal.enable,
        "demo 富样本应开启多模态且键名与后端一致"
    );
    assert_eq!(cfg.multimodal.max_images_per_turn, 2);
}

// ---------------------------------------------------------------------------
// 5. `LlmRunner` Token 用量 / 缓存命中 / 延迟 / 失败统计
// ---------------------------------------------------------------------------

struct UsageModel;
impl ChatModel for UsageModel {
    fn complete(
        &self,
        _req: &CompletionRequest,
        _cancel: CancelFlag,
    ) -> Result<CompletionResponse, LlmError> {
        Ok(CompletionResponse {
            text: "hi".into(),
            finish_reason: Some("stop".into()),
            tool_calls: Vec::new(),
            usage: Some(TokenUsage {
                prompt_tokens: 1000,
                completion_tokens: 50,
                cache_hit_tokens: Some(800),
                cache_miss_tokens: Some(200),
            }),
            elapsed_ms: 210,
            chunks: 4,
        })
    }
}

struct FailModel;
impl ChatModel for FailModel {
    fn complete(
        &self,
        _req: &CompletionRequest,
        _cancel: CancelFlag,
    ) -> Result<CompletionResponse, LlmError> {
        Err(LlmError::Auth)
    }
}

#[test]
fn runner_records_tokens_cache_latency_and_noncancel_failures() {
    let tmp = TempDir::new("runner-metrics");
    let quota = wxlink_state::quota::QuotaConfig {
        enabled: false,
        ..Default::default()
    };
    let runner = LlmRunner::new(Arc::new(UsageModel), quota.clone())
        .with_quota_state_path(tmp.0.join("q1.json"));
    let req = CompletionRequest {
        model: "m".into(),
        messages: vec![ChatMessage::system("s"), ChatMessage::user("u")],
        max_tokens: 32,
        temperature: None,
        stream: true,
        json_mode: false,
        include_usage: true,
        top_p: Some(0.9),
        presence_penalty: Some(0.1),
        strip_images_on_reject: true,
        tools: Vec::new(),
        tool_choice: None,
        strip_tools_on_reject: false,
        timeout_total: Duration::from_secs(5),
    };
    runner
        .complete_chat(req.clone(), CancelFlag::new())
        .unwrap();
    runner
        .complete_chat(req.clone(), CancelFlag::new())
        .unwrap();
    let st = runner.stats();
    assert_eq!(st.chat_calls, 2);
    assert_eq!(st.prompt_tokens, 2000);
    assert_eq!(st.completion_tokens, 100);
    assert_eq!(st.cache_hit_tokens, 1600);
    assert_eq!(st.failures, 0);

    let frunner =
        LlmRunner::new(Arc::new(FailModel), quota).with_quota_state_path(tmp.0.join("q2.json"));
    let _ = frunner.complete_chat(req, CancelFlag::new());
    assert_eq!(frunner.stats().failures, 1);
}

#[test]
fn image_numbering_follows_loaded_urls_not_candidate_order() {
    // 防张冠李戴回归：第 1 张候选图读取失败，第 2 张成功 → urls 里只有第 2 张的数据，
    // 文本里第 1 张必须标注未附像素，而成功的这张图必须被标为「第 1 张图」而不是「第 2 张图」。
    let cfg = config_with(
        "",
        "",
        "[multimodal]\nenable = true\nmax_images_per_turn = 2",
    );
    let mut rig = Rig::new(cfg, true);
    rig.history
        .fail_image_ids
        .lock()
        .unwrap()
        .push("901".into());
    rig.push_image("wxid_a", "901", 0, 0, false);
    rig.push_image("wxid_a", "902", 40, 0, false);

    let jobs = reply_llm_jobs(rig.tick(1_600, 2));
    assert_eq!(jobs.len(), 1);
    let lu = jobs[0]
        .1
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .unwrap();
    assert_eq!(
        lu.images,
        vec!["data:image/jpeg;base64,IMG_902".to_string()]
    );
    assert!(
        lu.content.contains("第 1 张图"),
        "成功的第 2 个候选图在 urls 下标 0，文本必须标为第 1 张: {}",
        lu.content
    );
    assert!(
        !lu.content.contains("第 2 张图"),
        "绝不能出现指向不存在第 2 张附图的文本: {}",
        lu.content
    );
    assert!(
        lu.content.contains("未附上像素"),
        "失败的那张图要如实标注未附像素: {}",
        lu.content
    );
}

#[test]
fn context_length_retry_preserves_loaded_images() {
    let cfg = config_with(
        "",
        "",
        "[multimodal]\nenable = true\nmax_images_per_turn = 2",
    );
    let mut rig = Rig::new(cfg, true);
    rig.push_image("wxid_a", "801", 0, 0, false);
    let jobs1 = reply_llm_jobs(rig.tick(1_600, 2));
    assert_eq!(jobs1.len(), 1);
    assert_eq!(jobs1[0].1.messages.last().unwrap().images.len(), 1);

    // 第一次返回 context_length 错误 → 状态机紧预算重试，图片必须继续挂在新的请求里
    let retry_effects = rig.mgr.handle_event(SessionEvent::LlmFinished {
        job_id: jobs1[0].0,
        result: Err(wxlink_assistant::session::SessionFailure::new(
            "context_length",
            "context length exceeded",
        )),
        now: rig.now(1_700),
        now_unix: BASE_UNIX + 2,
    });
    let jobs2 = reply_llm_jobs(retry_effects);
    assert_eq!(jobs2.len(), 1, "context_length 应触发一次紧预算重试");
    assert_eq!(
        jobs2[0].1.messages.last().unwrap().images,
        vec!["data:image/jpeg;base64,IMG_801".to_string()],
        "紧预算重试绝不能丢掉已读好的图片"
    );
}

#[test]
fn rule_cache_invalidates_on_config_updated_and_keeps_session_overrides_separate() {
    let mut cfg = config_with("", "", "");
    cfg.keywords.insert("ping".into(), "global_v1".into());
    cfg.targets.push("wxid_b".into());
    cfg.allow.push("wxid_b".into());
    cfg.sessions.insert(
        "wxid_a".to_string(),
        wxlink_assistant::config::SessionConfig {
            keywords: [("ping".to_string(), "override_a_v1".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
    );
    // b 无规则覆盖（默认 SessionConfig）应直接命中全局规则表缓存
    cfg.sessions.insert(
        "wxid_b".to_string(),
        wxlink_assistant::config::SessionConfig::default(),
    );
    let mut rig = Rig::new(cfg, true);

    // 1) 会话 a 命中覆盖 v1（发完喂 deliver_done 腾出投递槽，模拟真实宿主回执）
    rig.push_incoming("wxid_a", "c1", "ping", false, "wxid_a", vec![], 0, 0);
    let e_a1 = rig.tick(1_600, 2);
    let d_a1 = delivers(&e_a1);
    assert!(
        d_a1.iter().any(|d| d.1 == "override_a_v1"),
        "应命中会话覆盖规则"
    );
    for (job_id, ..) in &d_a1 {
        rig.deliver_done(*job_id, true, 1_700);
    }

    // 2) 会话 b 命中全局 v1
    rig.push_incoming("wxid_b", "c2", "ping", false, "wxid_b", vec![], 2_000, 3);
    let e_b1 = rig.tick(3_600, 4);
    let d_b1 = delivers(&e_b1);
    assert!(
        d_b1.iter().any(|d| d.1 == "global_v1"),
        "无规则覆盖的会话应回退全局规则"
    );
    for (job_id, ..) in &d_b1 {
        rig.deliver_done(*job_id, true, 3_700);
    }

    // 3) 热更新配置：全局改 v2、会话覆盖也改 v2，验证缓存已清空不吃旧规则
    let mut cfg2 = rig.mgr.config().clone();
    cfg2.keywords.insert("ping".into(), "global_v2".into());
    cfg2.sessions
        .get_mut("wxid_a")
        .unwrap()
        .keywords
        .insert("ping".into(), "override_a_v2".into());
    rig.mgr
        .handle_event(SessionEvent::ConfigUpdated { config: cfg2 });

    rig.push_incoming("wxid_a", "c3", "ping", false, "wxid_a", vec![], 4_000, 5);
    let e_a2 = rig.tick(5_600, 6);
    assert!(
        delivers(&e_a2).iter().any(|d| d.1 == "override_a_v2"),
        "热更新后 a 应命中 v2 而不是缓存旧 v1，实际 effects: {e_a2:?}"
    );

    rig.push_incoming("wxid_b", "c4", "ping", false, "wxid_b", vec![], 6_000, 7);
    let e_b2 = rig.tick(7_600, 8);
    assert!(
        delivers(&e_b2).iter().any(|d| d.1 == "global_v2"),
        "热更新后 b 应命中全局 v2 而不是缓存旧 v1"
    );
}

#[test]
fn gui_demo_modern_fixture_parses_prices_and_billing_modes() {
    let demo = include_str!("../../wxlink-gui/src/demo.rs");
    let start = demo.find("const DEMO_CONFIG_MODERN: &str = r##\"").unwrap()
        + "const DEMO_CONFIG_MODERN: &str = r##\"".len();
    let end = demo[start..].find("\"##;").unwrap() + start;
    let toml = &demo[start..end];
    assert!(!toml.contains("model_subscriptions") && !toml.contains("subscription_plan"));
    let toml = toml
        .replace("${DEEPSEEK_API_KEY}", "synthetic-demo-main-key")
        .replace("${QWEN_API_KEY}", "synthetic-demo-fb-key");
    let cfg = BotConfig::parse(&toml).unwrap_or_else(|e| panic!("demo 严格 parse 失败: {e}"));
    let llm = cfg.llm.as_ref().unwrap();
    assert_eq!(llm.price_cache_hit, Some(0.2));
    assert_eq!(
        llm.fallback_models[1].billing_mode.as_deref(),
        Some("subscription")
    );
}

#[test]
fn removed_subscription_plan_keys_rejected_and_billing_mode_kept() {
    let base = "targets = [\"filehelper\"]\nallow = [\"filehelper\"]\nfallback = \"兜底\"\n";

    let with_plan_table =
        format!("{base}\n[[model_subscriptions]]\nname = \"p1\"\nwindow_prompts = 300\n");
    let err =
        BotConfig::parse(&with_plan_table).expect_err("已删除的 [[model_subscriptions]] 必须拒绝");
    assert!(err.contains("model_subscriptions"), "{err}");

    let with_llm_plan = format!(
        "{base}\n[llm]\nenabled = false\nbase_url = \"https://api.example.com/v1\"\napi_key = \"k\"\nmodel = \"m\"\nbilling_mode = \"subscription\"\nsubscription_plan = \"p1\"\n"
    );
    let err =
        BotConfig::parse(&with_llm_plan).expect_err("已删除的 llm.subscription_plan 必须拒绝");
    assert!(err.contains("subscription_plan"), "{err}");

    let with_fb_plan = format!(
        "{base}\n[llm]\nenabled = false\nbase_url = \"https://api.example.com/v1\"\napi_key = \"k\"\nmodel = \"m\"\n\n[[llm.fallback_models]]\nmodel = \"fb\"\nsubscription_plan = \"p1\"\n"
    );
    let err = BotConfig::parse(&with_fb_plan).expect_err("备选模型的 subscription_plan 必须拒绝");
    assert!(err.contains("subscription_plan"), "{err}");

    let pure_billing_mode = format!(
        "{base}\n[llm]\nenabled = false\nbase_url = \"https://api.example.com/v1\"\napi_key = \"k\"\nmodel = \"m\"\nsystem_prompt = \"\"\nbilling_mode = \"subscription\"\n"
    );
    let cfg = BotConfig::parse(&pure_billing_mode)
        .expect("包月订阅计费模式不应再强制要求 subscription_plan");
    assert_eq!(cfg.llm.as_ref().unwrap().billing_mode_str(), "subscription");
}
