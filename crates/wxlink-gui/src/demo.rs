//! 演示数据：只在 screenshot 特性下编译。
//!
//! # 为什么需要
//!
//! 截图验证是唯一能自证「界面画对了」的手段。但截图时通常没有 engine
//! 在跑，界面会是四个空心区域 —— 那样只能看出「没崩」，看不出
//! 气泡会不会重叠、左栏会不会被撑爆、标签会不会被截断。
//!
//! 所以给截图流程准备一份固定的假状态。它不会进正式产物：
//! 整个模块被 cfg(feature = "screenshot") 包着。

#![cfg(feature = "screenshot")]

use crate::dto::*;
use crate::fmt;
use crate::state::{group_messages, AppState, ConnState, LogLine};

/// 截图时要不要注入演示数据。
///
/// 默认不注入：那样截出来的是「engine 没跑」的真实界面，正好用来验证
/// 未连接状态不会崩、提示条和灰色状态灯都在。需要看完整布局时再设
/// WXLINK_GUI_DEMO=1。
pub fn enabled() -> bool {
    std::env::var("WXLINK_GUI_DEMO").is_ok_and(|v| v != "0" && !v.is_empty())
}

/// 截图专用：给聊天档案页注入一块内存纹理，验证预览面板的占位/缩放/中文排版。
/// 纹理由固定夹具像素生成，不读取真实附件，也不证明真实解密路径。
pub fn preview_fixture_enabled() -> bool {
    std::env::var("WXLINK_GUI_DEMO_PREVIEW").is_ok_and(|v| v != "0" && !v.is_empty())
}

pub fn preview_fixture(ctx: &eframe::egui::Context) -> crate::state::ArchivePreview {
    const W: usize = 480;
    const H: usize = 240;
    let mut pixels = Vec::with_capacity(W * H * 4);
    for y in 0..H {
        for x in 0..W {
            let fx = x as f32 / W as f32;
            let fy = y as f32 / H as f32;
            let card = (0.12..0.88).contains(&fx) && (0.16..0.84).contains(&fy);
            let stripe = ((x / 36 + y / 36) % 2) == 0;
            let (r, g, b) = if card {
                if stripe {
                    ((60.0 + 150.0 * fx) as u8, (120.0 + 90.0 * fy) as u8, 190)
                } else {
                    (236, (220.0 + 20.0 * fy) as u8, 180)
                }
            } else {
                ((28.0 + 25.0 * fx) as u8, (42.0 + 25.0 * fy) as u8, 72)
            };
            pixels.extend_from_slice(&[r, g, b, 255]);
        }
    }
    let image = eframe::egui::ColorImage::from_rgba_unmultiplied([W, H], &pixels);
    let texture = ctx.load_texture(
        "wxlink-demo-archive-preview",
        image,
        eframe::egui::TextureOptions::LINEAR,
    );
    crate::state::ArchivePreview {
        message_id: 2,
        title: "图片预览样张（截图夹具）.png".into(),
        info: "image/png · 480 × 240 · 仅内存预览，原件未改动 · 截图夹具像素不是真实解密结果"
            .into(),
        texture: Some(texture),
        error: None,
    }
}

/// 截图时是否演示草稿模式（顶栏标签 / 待批计数 / 气泡待审批徽标）。
fn draft_demo() -> bool {
    std::env::var("WXLINK_GUI_DEMO_DRAFT").is_ok_and(|v| v != "0" && !v.is_empty())
        || drafts_window_demo()
}

/// 截图时是否直接打开「待审批草稿」窗口并预置 3 条合成草稿。
///
/// 纯内存夹具：不触发 `bot_drafts` 网络拉取（app 的自动拉取在 demo 模式下直接短路），
/// 也不读取真实 `bot-drafts.json`。
pub fn drafts_window_demo() -> bool {
    std::env::var("WXLINK_GUI_DEMO_DRAFTS_WINDOW").is_ok_and(|v| v != "0" && !v.is_empty())
}

fn demo_config_section(sec: &str) -> crate::view::config::FormSection {
    use crate::view::config::FormSection;
    match sec {
        "group" => FormSection::GroupChat,
        "model" => FormSection::Model,
        "persona" => FormSection::Persona,
        "rules" => FormSection::RulesSafety,
        "enhance" | "wechat_enhance" => FormSection::WeChatEnhance,
        "access" | "access_control" => FormSection::AccessControl,
        _ => FormSection::Basic,
    }
}

fn apply_access_demo_fixture(state: &mut AppState) {
    state.config.open = true;
    state.config.tab = crate::state::ConfigTab::Form;
    state.config.form_section = crate::view::config::FormSection::AccessControl;
    state.access_control.fill_demo_fixture();
}

/// 用一份固定的数据填充状态。
pub fn fill(state: &mut AppState) {
    let now = fmt::now_unix();

    state.conn = ConnState::Connected {
        version: "0.1.0".into(),
        proto: 1,
    };
    state.status = Some(StatusData {
        wechat: WechatStatus {
            running: true,
            pid: Some(34260),
            responding: true,
            threads: 123,
            memory_mb: 3200.5,
            process_count: 5,
            version_dir: "4.2.0.52".into(),
        },
        payload: ReadyStatus {
            path: "C:/wxlink/wxlink_payload.dll".into(),
            ready: true,
        },
        injector: InjectorStatus {
            path: "C:/wxlink/wxlink_injector.exe".into(),
            ready: true,
            mode: "standard".into(),
            mode_source: "default".into(),
        },
        bot: BotStatus {
            running: true,
            live: false,
            received: 15,
            sent: 12,
            drafted: 0,
            drafts_pending: 0,
            draft_mode: false,
            // 截图里让这个数非 0，好验证「有回复被 dry-run 拦下」的提示条
            dry_runs: 2,
            skipped: 3,
            failed: 0,
            // 截图里让 LLM 是正常状态，避免警告条干扰其他验证
            llm_enabled: Some(true),
            llm_disabled_reason: None,
            context: None,
            muted_targets: vec!["wxid_old".into()],
            takeovers: vec![TakeoverItem {
                target: "wxid_group_a".into(),
                remaining_secs: 42,
            }],
            llm_metrics: Some(LlmMetricsData {
                chat_calls: 18,
                judge_calls: 6,
                failures: 1,
                prompt_tokens: 32_400,
                completion_tokens: 2_100,
                cache_hit_tokens: 21_000,
                last_latency_ms: 1_860,
                failover_count: 1,
                last_failover: Some("主模型(rate_limit) → 备选模型 deepseek-chat 接管成功".into()),
                fallback_models: vec!["deepseek-chat".into()],
            }),
            billing: Some(serde_json::json!({
                "quota": {
                    "enabled": true,
                    "calls_this_hour": 6,
                    "hour_limit": 30,
                    "calls_today": 24,
                    "day_limit": 200,
                    "cost_today": 0.8426,
                    "cost_limit": 5.0,
                    "month_cost": 12.3456,
                    "prompt_tokens_today": 486000,
                    "completion_tokens_today": 18500,
                    "cache_hit_tokens_today": 360000,
                    "cache_hit_rate_percent": 74.1,
                    "judge_calls_today": 6,
                    "judge_cost_today": 0.0123,
                    "by_model": {
                        "deepseek-chat": { "calls": 21, "prompt_tokens": 440000, "completion_tokens": 16000, "cache_hit_tokens": 330000, "cost": 0.8123 },
                        "qwen-plus": { "calls": 3, "prompt_tokens": 46000, "completion_tokens": 2500, "cache_hit_tokens": 30000, "cost": 0.0303 }
                    }
                },
                "note": "演示数据（demo 模式纯内存）"
            })),
            source: None,
        },
        watch: WatchStatus {
            running: true,
            targets: vec!["wxid_demopeer".into()],
            seen: 40,
            ..Default::default()
        },
        rate_limit: RateLimitStatus {
            enabled: true,
            min_interval_secs: Some(2),
            per_target_max: Some(10),
            per_secs: 60,
            last_send_ago_secs: Some(8.0),
            global_recent: 1,
            global_max: None,
            quiet_hours: None,
            load_error: None,
            targets_tracked: 1,
            state_path: "%TEMP%/wxlink-ratelimit.json".into(),
        },
        sessions_cached: true,
        sessions_age_secs: Some(12),
        clients: Some(1),
        wechat_error: None,
        llm_quota: Some(LlmQuota {
            enabled: true,
            calls_this_hour: 3,
            hour_limit: 30,
            calls_today: 12,
            day_limit: 200,
            cost_today: 0.27,
            cost_limit: 5.0,
        }),
        ..Default::default()
    });
    if draft_demo() {
        if let Some(st) = state.status.as_mut() {
            // 草稿模式即使 live=true 也不直接发送，顶栏要显示 draft 标签和待批计数
            st.bot.draft_mode = true;
            st.bot.live = true;
            st.bot.dry_runs = 0;
            st.bot.drafted = 3;
            st.bot.drafts_pending = 3;
        }
    }

    state.sessions = vec![
        session("wxid_demopeer", "小满", false, "Msg_f0fd", now - 120, 803),
        session(
            "wxid_file",
            "文件传输助手",
            false,
            "Msg_file",
            now - 700,
            42,
        ),
        session(
            "wxid_group_a",
            "技术交流群",
            true,
            "Msg_group",
            now - 5_400,
            12_345,
        ),
        session(
            "wxid_old",
            "很久没联系的人",
            false,
            "Msg_old",
            now - 3 * 86_400,
            7,
        ),
        session("wxid_never", "从没说过话的表", false, "Msg_never", 0, 0),
    ];
    state.sessions_note = "5 个会话 · 数据来自 12 秒前".to_string();
    state.selected = Some(0);
    state.messages_target = "小满".to_string();
    state.messages_note = "共 6 条".to_string();

    if std::env::var("WXLINK_GUI_DEMO_BOT_PANEL").is_ok_and(|v| v != "0" && !v.is_empty()) {
        state.bot_panel.open = true;
        state.bot_panel.nick_draft = "蒹葭".into();
        state.bot_panel.mood_slider = 82;
        state.bot_panel.test_sender = "小满".into();
        state.bot_panel.test_input = "今天加班累死啦".into();
        state.bot_panel.mood_data = Some(Ok(BotMoodData {
            ok: true,
            target: "wxid_demopeer".into(),
            mood: 82,
            tone: "心里敞亮".into(),
            nickname: "蒹葭".into(),
            intimacy: "铁瓷死党（已经很熟了，说话放松自然）".into(),
            last_reason: "对方夸我写代码靠谱，我当时美滋滋的".into(),
            updated_at: now - 300,
            dims: [
                ("happy".into(), 32),
                ("sweet".into(), 24),
                ("calm".into(), 18),
            ]
            .into_iter()
            .collect(),
            facts: vec![
                "对方作息偏夜猫子，经常凌晨写代码".into(),
                "对方平时喜欢喝冰美式".into(),
            ],
        }));
        if std::env::var("WXLINK_GUI_DEMO_BOT_TEST").is_ok() {
            state.bot_panel.tab = crate::state::BotPanelTab::Test;
            state.bot_panel.test_result_mode = Some("reply".into());
            state.bot_panel.test_result = Some(Ok(BotTestData {
                ok: true,
                target: "wxid_demopeer".into(),
                is_group: false,
                speaker: "小满".into(),
                reply: Some("没听明白 你再说一遍？".into()),
                source: Some("fallback".into()),
                llm_ms: None,
                context: Some(ContextUsage {
                    tokens: 2480,
                    budget: 150_000,
                    percent: 2,
                    history_total: 18,
                    history_full: 8,
                    history_compressed: 10,
                    history_folded: 0,
                    history_truncated: 2,
                    output_reserve: 300,
                    compressed: false,
                }),
                system_preview: "【当前时间】2026-12-08 周二 22:55（晚上）\n【会话】这是一对一私聊，对方是「小满」。".into(),
                note: None,
                // 让截图同时覆盖门禁拦截黄框、兜底/失败提示与完整模型消息列表。
                gate: Some(BotGateInfo {
                    would_trigger: false,
                    blocked_by: Some("allow".into()),
                    reason: Some("目标会话不在发送白名单 allow 中".into()),
                }),
                llm_enabled: Some(true),
                llm_disabled_reason: None,
                messages_preview: vec![
                    ChatTurnPreview {
                        role: "system".into(),
                        content: "你是「阿宁」，说话自然口语化，像朋友聊天一样简短回应。".into(),
                    },
                    ChatTurnPreview {
                        role: "user".into(),
                        content: "【会话背景】这是一对一私聊，对方是「小满」，你们关系很熟。".into(),
                    },
                    ChatTurnPreview {
                        role: "assistant".into(),
                        content: "今天忙不忙呀？".into(),
                    },
                    ChatTurnPreview {
                        role: "user".into(),
                        content: "【本轮新消息】小满：今天加班累死啦".into(),
                    },
                ],
                images_attached: 0,
                failure: Some(DecisionFailure {
                    kind: "model_timeout".into(),
                    message: "模型请求超时（30s）未返回，已降级到兜底话术".into(),
                }),
            }));
        }
    }

    if drafts_window_demo() {
        inject_demo_drafts(state, now);
    }

    let messages = vec![
        message(now - 900, "小满", "今天有点累", false),
        message(now - 890, "小满", "不想动", false),
        message(now - 300, "我", "累就先歇会儿，别硬撑。", true),
        message(now - 120, "我", "要不要我帮你查一下明天的日程？", true),
        message(now - 110, "我", "顺便把那个报表也做了。", true),
        message(now - 60, "小满", "好，麻烦你了", false),
    ];
    state.bubbles = group_messages(&messages);

    // 给第三条（自己发的）挂一条自动回复决策：这正是界面上最容易出错的渲染
    if let Some(bubble) = state.bubbles.get_mut(2) {
        bubble.decision = Some(DecisionEvent {
            table: Some("Msg_f0fd".into()),
            text: Some("今天有点累".into()),
            action: Some("replied".into()),
            source: Some("llm".into()),
            llm_ms: Some(1962),
            reply: Some("累就先歇会儿，别硬撑。".into()),
            reason: None,
            ..Default::default()
        });
    }
    if let Some(bubble) = state.bubbles.get_mut(5) {
        bubble.decision = Some(if draft_demo() {
            DecisionEvent {
                table: Some("Msg_f0fd".into()),
                text: Some("好，麻烦你了".into()),
                action: Some("drafted".into()),
                source: Some("llm".into()),
                llm_ms: Some(1180),
                reply: Some("不麻烦，正好一起弄完。".into()),
                reason: None,
                ..Default::default()
            }
        } else {
            DecisionEvent {
                table: Some("Msg_f0fd".into()),
                text: Some("好，麻烦你了".into()),
                action: Some("skipped".into()),
                source: Some("none".into()),
                llm_ms: None,
                reply: None,
                reason: Some("自己发的消息（防死循环）".into()),
                ..Default::default()
            }
        });
    }

    // 再放一条「主动插话跳过」和一条「模型失败未兜底」样本，截图能同时核对普通跳过原因内联与红色模型失败徽章。
    if let Some(bubble) = state.bubbles.get_mut(0) {
        bubble.decision = Some(DecisionEvent {
            table: Some("Msg_f0fd".into()),
            text: Some("今天有点累".into()),
            action: Some("skipped".into()),
            source: Some("none".into()),
            llm_ms: None,
            reply: None,
            reason: Some(
                "模型调用失败（网络连接：HTTPS 发送请求失败：连接被中止/重置 0x80072EFE），未配置兜底，本轮保持沉默"
                    .into(),
            ),
            failure: Some(DecisionFailure {
                kind: "network".into(),
                message: "HTTPS 发送请求失败：连接被中止/重置 0x80072EFE".into(),
            }),
            ..Default::default()
        });
    }
    if let Some(bubble) = state.bubbles.get_mut(1) {
        bubble.decision = Some(DecisionEvent {
            table: Some("Msg_f0fd".into()),
            text: Some("不想动".into()),
            action: Some("skipped".into()),
            source: Some("none".into()),
            llm_ms: None,
            reply: None,
            reason: Some("主动插话冷却中（剩余 32 秒）".into()),
            ..Default::default()
        });
    }

    if let Some(st) = state.status.as_mut() {
        st.read.mode = "readonly_snapshot".into();
        st.read.injects = false;
        st.dll_guard.profile = Some(crate::dto::GuardProfile {
            version: "4.2.0.52".into(),
            verified: true,
            send_ready: true,
        });
    }
    // 引擎与读取控制面板截图夹具：open / confirm / inject 三种视觉形态（纯内存状态，不发网络）。
    if let Ok(mode) = std::env::var("WXLINK_GUI_DEMO_PANEL") {
        match mode.as_str() {
            "open" => {
                state.engine_panel.open = true;
                state.engine_panel.set_notice(
                    true,
                    "已重新探测 5 个微信进程，清理旧解密快照并强制刷新会话（42 ms）",
                );
            }
            "confirm" => {
                state.engine_panel.open = true;
                state.engine_panel.confirm_inject = true;
            }
            "inject" => {
                state.engine_panel.open = true;
                if let Some(st) = state.status.as_mut() {
                    st.read.mode = "payload_resident_experimental".into();
                    st.read.injects = true;
                    st.read.stats = Some(serde_json::json!({
                        "requests": 18,
                        "succeeded": 16,
                        "failed": 2,
                        "injections": 2,
                        "warm_reuses": 14,
                        "last_ms": 96
                    }));
                }
                state.engine_panel.set_notice(
                    true,
                    "已切换为注入读取（常驻 payload 实验）。尚未执行查询，点「执行一次读取测试」或「重读」后才会按需注入 DLL。",
                );
            }
            _ => {}
        }
    }

    // 导出抽屉截图验证：支持多格式、批量勾选、媒体解密、实时进度/结果反馈
    if std::env::var("WXLINK_GUI_DEMO_EXPORT").is_ok_and(|v| v != "0" && !v.is_empty()) {
        state.export_panel.format = "html".into();
        state.export_panel.batch_mode = true;
        state
            .export_panel
            .selected_targets
            .insert("wxid_demopeer".into());
        state
            .export_panel
            .selected_targets
            .insert("wxid_group_a".into());
        state.export_panel.include_media = true;
        state.export_panel.incremental = true;
        state.export_panel.after_text = "2026-11-01".into();
        state.export_panel.stage = "done".into();
        state.export_panel.media_summary = "媒体成功 18，V2缺密钥 0".into();
        state.export_panel.last_out_path =
            "C:\\Users\\demo\\backups\\小满_wxid_demopeer.html".into();
        state.backup_prompt = Some(crate::state::BackupPrompt {
            target: "wxid_demopeer".into(),
            title: "小满".into(),
            out_path: "C:\\Users\\demo\\backups".into(),
            running: false,
            last_result: Some(Ok(
                "已导出 2 个会话共 13,148 条（耗时 1.8s）→ C:\\Users\\demo\\backups\\小满_wxid_demopeer.html".into(),
            )),
        });
    }

    // 配置编辑器：给一份真实形状的配置，截图时能验证表单排版、
    // 长文本折行、以及「配置有效」提示条。
    if std::env::var("WXLINK_GUI_DEMO_CONFIG").is_ok() {
        state.config.open = true;
        state.config.path = "C:\\Users\\demo\\wxlink\\bot-config.toml".into();
        // WXLINK_GUI_DEMO_CONFIG_END=1 时只显示 LLM + 配额那一段。
        //
        // 配置表单比窗口高，截图一次拍不全。与其想办法滚动（egui 的
        // vertical_scroll_offset 对未布局内容不生效），不如换一份短配置 ——
        // 直接验证下半部分控件本身画得对不对。
        let text = if std::env::var("WXLINK_GUI_DEMO_CONFIG_END").is_ok() {
            DEMO_CONFIG_LLM
        } else if std::env::var("WXLINK_GUI_DEMO_CONFIG_RICH").is_ok() {
            DEMO_CONFIG_MODERN
        } else {
            DEMO_CONFIG
        };
        state.config.text = text.to_string();
        state.config.valid = true;
        state.config.dirty = true;
        state.config.last_validated_text = text.to_string();
        if let Ok(f) = crate::view::config::model::from_toml(text) {
            state.config.form = f;
        }
        if let Ok(sec) = std::env::var("WXLINK_GUI_DEMO_CONFIG_SECTION") {
            state.config.form_section = demo_config_section(&sec);
        }
        if let Ok(bmode) = std::env::var("WXLINK_GUI_DEMO_BILLING_ONLY") {
            state.config.form_section = crate::view::config::FormSection::Model;
            if bmode == "models_err" {
                #[cfg(feature = "screenshot")]
                {
                    state.config.models_query.models.clear();
                    state.config.balance_query.text = None;
                    state.config.models_query.error = Some(
                        "拉取模型列表连接失败（HTTPS 发送请求失败：连接被中止/重置：对端服务器或中间网关强制断开连接（国内云机房常见于域名未通过 ICP 备案被机房拦截、域名已下线或被封；换本机代理无效时需更换可用接口地址）（HRESULT 0x80072EFE））"
                            .to_string(),
                    );
                }
            } else {
                state.config.models_query.models = vec![
                    serde_json::json!({"id": "deepseek-chat", "price_input": 2.0, "price_cache_hit": 0.2, "price_output": 3.0, "supports_vision_hint": false}),
                    serde_json::json!({"id": "qwen-vl-plus", "price_input": 1.0, "price_cache_hit": 1.0, "price_output": 2.5, "supports_vision_hint": true}),
                    serde_json::json!({"id": "deepseek-reasoner", "price_input": 2.0, "price_cache_hit": 0.2, "price_output": 3.0, "supports_vision_hint": false}),
                ];
                state.config.balance_query.text =
                    Some("可用总余额：48.50 CNY（赠送 10.00 + 充值 38.50）".to_string());
            }
        }
        // 截图验证原文视图用
        if std::env::var("WXLINK_GUI_DEMO_RAW").is_ok() {
            state.config.tab = crate::state::ConfigTab::Raw;
        }
        // 截图验证联系人选择器用
        if std::env::var("WXLINK_GUI_DEMO_PICKER").is_ok() {
            state
                .picker
                .open_for("监控会话", state.config.form.targets.clone());
        }
        // 截图验证乐观并发冲突保护横幅与 bot 启动校验温和提示（纯内存状态，不覆盖任何磁盘文件）。
        if std::env::var("WXLINK_GUI_DEMO_CONFIG_CONFLICT").is_ok() {
            state.config.rev = Some("rev-demo-old".into());
            state.config.conflict = Some(
                "配置已被其它窗口或程序修改，未覆盖你的修改：为保护未保存编辑，本次保存已取消。请点击「重新加载」加载最新配置后再编辑（你的修改可先复制备份）"
                    .to_string(),
            );
        }
        if std::env::var("WXLINK_GUI_DEMO_BOT_VALID").is_ok() {
            state.config.bot_valid = Some(false);
            state.config.bot_problems = vec![
                "监控会话 targets 为空，自动回复不会处理任何会话".into(),
                "未配置发送白名单 allow".into(),
            ];
        }
    }

    // 独立原生窗口截图夹具（纯内存，绝不发网络请求、不读真实 bot-config.toml）：
    // WXLINK_GUI_DEMO_PANEL=config_win | recall_win | both
    // 可配 WXLINK_GUI_DEMO_CONFIG_SECTION=basic|model|group|persona|rules|enhance|access
    //      WXLINK_GUI_DEMO_CONFIG_FILTER=<左栏关键词>
    //      WXLINK_GUI_RECALL_SECTION=channel1|channel2|records
    //      WXLINK_GUI_RECALL_FILTER=<防撤回左栏关键词>
    // 注意放在本函数末尾附近：前面可能已被 WXLINK_GUI_DEMO_CONFIG 改过 config，这里统一覆盖成干净可预期夹具。
    if let Ok(panel) = std::env::var("WXLINK_GUI_DEMO_PANEL") {
        if matches!(panel.as_str(), "config_win" | "both") {
            let text = format!(
                "{DEMO_CONFIG}\n# 防撤回通道2（默认关闭）\n[recall_guard]\nenabled = false\nfilter_session = \"\"\ndry_run = false\nbadge_enabled = true\nbadge_text = \"已防撤回\"\n"
            );
            state.config.open = true;
            state.config.tab = crate::state::ConfigTab::Form;
            state.config.path =
                "C:\\Users\\demo\\AppData\\Local\\wxlink\\config\\bot-config.toml".into();
            state.config.text = text.clone();
            state.config.last_validated_text = text;
            state.config.valid = true;
            state.config.dirty = true;
            state.config.last_edit_at = None;
            state.config.server_error = None;
            state.config.conflict = None;
            state.config.bot_valid = Some(true);
            state.config.bot_problems.clear();
            state.config.sidebar_filter =
                std::env::var("WXLINK_GUI_DEMO_CONFIG_FILTER").unwrap_or_default();
            if let Ok(f) = crate::view::config::model::from_toml(&state.config.text) {
                state.config.form = f;
            }
            state.config.form_section = demo_config_section(
                &std::env::var("WXLINK_GUI_DEMO_CONFIG_SECTION").unwrap_or_default(),
            );
        }
        if matches!(panel.as_str(), "recall_win" | "both") {
            use crate::state::recall_settings::{RecallGuardForm, UiEnhanceForm, WeChatEnhanceSub};
            let sub = match std::env::var("WXLINK_GUI_RECALL_SECTION")
                .unwrap_or_default()
                .as_str()
            {
                "drawing" | "enhance" | "wechat_enhance" => WeChatEnhanceSub::Drawing,
                "channel1" => WeChatEnhanceSub::Channel1,
                "records" => WeChatEnhanceSub::Records,
                _ => WeChatEnhanceSub::Channel2,
            };
            let rs_text = format!(
                "[meta]\nweixin_version = \"4.2.1.57\"\n\n[recall]\nverified = true\ncall_site_rva = 0x17AAF3A\ntarget_fn_rva = 0x17AAF90\nexpected_call_hex = \"e8 51 00 00 00\"\nnewmsgid_offset = 0x248\nsession_offset = 0x270\nret_value = 1\nxml_ptr_offset = 0x150\nenabled = {}  # 已启用全量拦截\nall_sessions = true\nfilter_session = \"\"\ndry_run = false\nbadge_enabled = true\nbadge_text = \"已防撤回\"\nheartbeat_timeout_ms = 5000\n\n[ui_enhance]\nenabled = true\nshow_seconds = true\nshow_sender_wxid = true\nshow_group_role = true\nshow_sender_name = false\nplacement = \"beside_bubble\"\n",
                if matches!(sub, WeChatEnhanceSub::Channel2) { "true" } else { "false" }
            );
            let now = fmt::now_unix();
            let mk_item =
                |source: &str, session_wxid: &str, sender: &str, orig: &str, ts: i64, id: u32| {
                    RecallItem {
                        server_id: format!("srv-{ts}-{id}"),
                        tip_local_id: format!("{id}"),
                        tip_text: format!("\"{sender}\" 撤回了一条消息"),
                        session: session_wxid.into(),
                        sender: sender.into(),
                        sender_wxid: session_wxid.into(),
                        orig_kind: "text".into(),
                        orig_text: orig.into(),
                        orig_local_id: format!("{id}"),
                        orig_db: "message_3.db".into(),
                        orig_created_at: ts - 40,
                        recalled_at: ts,
                        source: source.into(),
                        orig_media_path: String::new(),
                        has_media_file: false,
                    }
                };
            let archive_items = vec![
                mk_item(
                    "tip",
                    "wxid_demo_peer_a",
                    "示例好友",
                    "今晚八点老地方见，别迟到啦",
                    now - 180,
                    61,
                ),
                mk_item(
                    "diff",
                    "wxid_peer_second",
                    "另一位好友",
                    "这句是滑窗差集补捞到的原文",
                    now - 1500,
                    52,
                ),
            ];
            let external_items = vec![
                mk_item(
                    "external",
                    "wxid_demo_peer_a",
                    "示例好友",
                    "周末去爬山看日出，票我已经买好了",
                    now - 60,
                    64,
                ),
                mk_item(
                    "external",
                    "wxid_peer_second",
                    "另一位好友",
                    "全量模式也能拦住别的会话撤回",
                    now - 30,
                    65,
                ),
                mk_item(
                    "dry_run",
                    "wxid_demo_peer_a",
                    "示例好友",
                    "dry-run 试拦探针留档示例原文",
                    now - 420,
                    59,
                ),
            ];
            state.config.open = true;
            state.config.tab = crate::state::ConfigTab::Form;
            state.config.form_section = crate::view::config::FormSection::WeChatEnhance;
            state.config.wechat_enhance_sub = sub;
            state.config.sidebar_filter =
                std::env::var("WXLINK_GUI_DEMO_CONFIG_FILTER").unwrap_or_default();
            state.recall_settings = crate::state::RecallSettingsState {
                section: if matches!(sub, WeChatEnhanceSub::Channel1) {
                    crate::state::recall_settings::RecallSection::Channel1
                } else if matches!(sub, WeChatEnhanceSub::Records) {
                    crate::state::recall_settings::RecallSection::Records
                } else {
                    crate::state::recall_settings::RecallSection::Channel2
                },
                sidebar_filter: String::new(),
                path: "C:\\Users\\demo\\profiles\\4.2.1.57.toml".into(),
                version: "4.2.1.57".into(),
                text: rs_text.clone(),
                form: RecallGuardForm::from_toml(&rs_text).unwrap_or_default(),
                enhance_form: UiEnhanceForm::from_toml(&rs_text).unwrap_or_default(),
                valid: true,
                last_validated_text: rs_text.clone(),
                rev: Some("demo-rev-1".into()),
                guard_status: serde_json::json!({
                    "running": true, "enabled": true, "installed": true,
                    "all_sessions": true, "filter_session": "",
                    "dry_run": false, "badges_enabled": true,
                    "heartbeat_timeout_ms": 5000, "active_secs_now": 12
                }),
                enhance_status: serde_json::json!({
                    "running": true, "enabled": true, "phase": "ok",
                    "session": "90000000022@chatroom", "is_group": true,
                    "visible_rows": 10, "matched_rows": 9, "drawn_tags": 8,
                    "owner": "wxid_demo_owner", "admin_count": 3,
                    "placement": "beside_bubble", "last_error": serde_json::Value::Null
                }),
                archive_items,
                external_items,
                external_available: true,
                records_note: "通道1 留档 2 条 · 通道2 记录 3 条".into(),
                ..Default::default()
            };
        }
    }

    // demo 路径统一指向虚构的 C:\Users\demo，纯离线 demo（未设 CATALOG 变量）也不泄露本机用户名。
    state.catalog.db_path =
        "C:\\Users\\demo\\AppData\\Local\\WxLink\\catalog\\catalog.sqlite".into();
    state.catalog.site_out = "C:\\Users\\demo\\AppData\\Local\\WxLink\\archive-site".into();
    state.catalog.vault_path = "C:\\Users\\demo\\AppData\\Local\\WxLink\\backups\\wechat-db".into();
    state.catalog.account_dir = "C:\\Users\\demo\\Documents\\xwechat_files\\wxid_demo".into();
    fill_browse_fixtures(state);

    if let Ok(page) = std::env::var("WXLINK_GUI_DEMO_CATALOG") {
        state.catalog.page = match page.as_str() {
            "backup" => crate::state::AppPage::Backup,
            "records" => crate::state::AppPage::Records,
            "browse" => crate::state::AppPage::Browse,
            _ => crate::state::AppPage::Live,
        };
        state.catalog.chats = vec![
            wxlink_catalog::ChatInfo {
                chat_wxid: "wxid_demo_a".into(),
                display_name: "老王".into(),
                chat_type: "direct".into(),
                message_count: 472,
                first_time: now - 86_400 * 300,
                last_time: now - 3_600,
                table_name: "Msg_demo_a".into(),
            },
            wxlink_catalog::ChatInfo {
                chat_wxid: "wxid_demo_b".into(),
                display_name: "项目小群".into(),
                chat_type: "group".into(),
                message_count: 16,
                first_time: now - 86_400 * 30,
                last_time: now - 86_400,
                table_name: "Msg_demo_b".into(),
            },
            wxlink_catalog::ChatInfo {
                chat_wxid: "wxid_demo_c".into(),
                display_name: "家人".into(),
                chat_type: "direct".into(),
                message_count: 20,
                first_time: now - 86_400 * 20,
                last_time: now - 7_200,
                table_name: "Msg_demo_c".into(),
            },
        ];
        state.catalog.selected_chats.insert("wxid_demo_a".into());
        state.catalog.selected_chats.insert("wxid_demo_b".into());
        state.catalog.rule_name = "低附件会话".into();
        state.catalog.days = "90".into();
        state.catalog.kinds.insert("text".into());
        state.catalog.kinds.insert("image".into());
        state.catalog.attachments = wxlink_catalog::AttachmentMode::Copy;
        state.catalog.auto_run = true;
        state.catalog.status = format!(
            "扫描到 {} 个候选会话；勾选后设置范围并解析。",
            state.catalog.chats.len()
        );
        state.catalog.last_report =
            "解析完成：2 个会话，488 条消息，8 个附件，跳过 57 条，2.26s".into();
        state.catalog.rules = vec![wxlink_catalog::Rule {
            id: Some(1),
            name: "低附件会话".into(),
            chats: Some(vec!["wxid_demo_a".into(), "wxid_demo_b".into()]),
            days: Some(90),
            after_time: None,
            before_time: None,
            kinds: vec!["text".into(), "image".into()],
            attachments: wxlink_catalog::AttachmentMode::Copy,
            auto_run: true,
        }];
        state.catalog.stats = Some(wxlink_catalog::CatalogStats {
            sources: 2,
            conversations: 4,
            messages: 524,
            attachments: 8,
            attachment_bytes: 14_905_000,
            orphan_attachments: 0,
            orphan_attachment_bytes: 0,
        });
        state.catalog.sources = vec![
            wxlink_catalog::SourceView {
                id: 1,
                kind: "wechat_snapshot".into(),
                label: "wxid_demo".into(),
                account: "wxid_demo".into(),
                path: state.catalog.vault_path.clone(),
                imported_at: fmt::now_unix().to_string(),
                conversations: 3,
                messages: 508,
            },
            wxlink_catalog::SourceView {
                id: 2,
                kind: "external_json".into(),
                label: "旧手机导出.json".into(),
                account: "external".into(),
                path: "D:\\旧手机导出.json".into(),
                imported_at: fmt::now_unix().to_string(),
                conversations: 1,
                messages: 16,
            },
        ];
        state.catalog.known_kinds = vec![
            "text".into(),
            "image".into(),
            "file".into(),
            "voice".into(),
            "video".into(),
            "chat_record".into(),
            "system".into(),
        ];
        state.catalog.conversations = vec![
            wxlink_catalog::ConversationView {
                id: 1,
                source_id: 1,
                source_label: "wxid_demo".into(),
                source_kind: "wechat_snapshot".into(),
                account: "wxid_demo".into(),
                chat_wxid: "wxid_demo_a".into(),
                display_name: "老王".into(),
                chat_type: "direct".into(),
                last_time: now - 3_600,
                last_time_text: "2026-12-24 00:30:00".into(),
                message_count: 472,
            },
            wxlink_catalog::ConversationView {
                id: 2,
                source_id: 1,
                source_label: "wxid_demo".into(),
                source_kind: "wechat_snapshot".into(),
                account: "wxid_demo".into(),
                chat_wxid: "wxid_demo_b".into(),
                display_name: "项目小群".into(),
                chat_type: "group".into(),
                last_time: now - 86_400,
                last_time_text: "2026-12-23 00:30:00".into(),
                message_count: 16,
            },
            wxlink_catalog::ConversationView {
                id: 3,
                source_id: 2,
                source_label: "旧手机导出.json".into(),
                source_kind: "external_json".into(),
                account: "external".into(),
                chat_wxid: "external:旧手机群".into(),
                display_name: "旧手机群".into(),
                chat_type: "imported".into(),
                last_time: now - 86_400 * 400,
                last_time_text: "2025-11-19 20:00:00".into(),
                message_count: 16,
            },
        ];
        state.catalog.selected_conversation = Some(1);
        state.catalog.messages = vec![
            wxlink_catalog::MessageView {
                id: 1,
                conversation_id: 1,
                source_id: 1,
                source_label: "wxid_demo".into(),
                source_kind: "wechat_snapshot".into(),
                conversation_display: "老王".into(),
                chat_wxid: "wxid_demo_a".into(),
                shard: "message_0.db".into(),
                local_id: "1001".into(),
                sort_seq: 1001,
                create_time: now - 7_200,
                time_text: "2026-12-23 23:20:00".into(),
                local_type: 1,
                kind: "text".into(),
                is_self: false,
                sender_wxid: "wxid_demo_a".into(),
                sender_display: "老王".into(),
                text: "明天下午三点开个短会，确认下备份范围。".into(),
                quote_text: String::new(),
                detail_json: "{}".into(),
                media_status: String::new(),
                attachment: None,
            },
            wxlink_catalog::MessageView {
                id: 2,
                conversation_id: 2,
                source_id: 1,
                source_label: "wxid_demo".into(),
                source_kind: "wechat_snapshot".into(),
                conversation_display: "项目小群".into(),
                chat_wxid: "wxid_demo_b".into(),
                shard: "message_0.db".into(),
                local_id: "2001".into(),
                sort_seq: 2001,
                create_time: now - 3_600,
                time_text: "2026-12-24 00:30:00".into(),
                local_type: 3,
                kind: "image".into(),
                is_self: true,
                sender_wxid: "wxid_me".into(),
                sender_display: "我".into(),
                text: "[图片] 界面设计草稿".into(),
                quote_text: String::new(),
                detail_json: "{}".into(),
                media_status: "located".into(),
                attachment: Some(wxlink_catalog::AttachmentView {
                    sha256: "demo".into(),
                    size: 204_800,
                    mime: "image/png".into(),
                    ext: "dat".into(),
                    original_name: "界面设计草稿.png".into(),
                    stored_path: "attachments/demo.dat".into(),
                    source_path: String::new(),
                }),
            },
            wxlink_catalog::MessageView {
                id: 3,
                conversation_id: 1,
                source_id: 2,
                source_label: "旧手机导出.json".into(),
                source_kind: "external_json".into(),
                conversation_display: "旧手机群".into(),
                chat_wxid: "external:旧手机群".into(),
                shard: "external".into(),
                local_id: "3".into(),
                sort_seq: 3,
                create_time: now - 86_400 * 400,
                time_text: "2025-11-19 20:00:00".into(),
                local_type: 0,
                kind: "text".into(),
                is_self: false,
                sender_wxid: "老同学".into(),
                sender_display: "老同学".into(),
                text: "这是从旧手机导出的聊天记录，导入后可以和本机记录一起查看。".into(),
                quote_text: String::new(),
                detail_json: "{}".into(),
                media_status: String::new(),
                attachment: None,
            },
        ];
        state.catalog.view_note =
            "当前显示 3 条（单次最多 2000 条；筛选条件改变后点“查询”）".into();
    }

    state.logs = vec![
        line("info", "已连接 engine 0.1.0（协议 v1）"),
        line("info", "会话扫描完成：579 张表，耗时 2.2s"),
        line("info", "自动回复：精确匹配「在吗」→「在的，怎么了」"),
        line("info", "自动回复 · LLM 1.9s →「累就先歇会儿，别硬撑。」"),
        line("warn", "限流：同一目标 60 秒内已发 2 条，本条等待 1.8s"),
        line("info", "发送成功 seq=20246"),
    ]
    .into_iter()
    .collect();

    // 日志浮层与未读角标的截图夹具开关（仅在 screenshot 特性下编译）：
    // - WXLINK_GUI_DEMO_LOG_PANEL=1：展开日志浮层窗口
    // - WXLINK_GUI_DEMO_LOG_UNREAD=1：制造未读错误/警告角标（不打开浮层）
    if std::env::var("WXLINK_GUI_DEMO_LOG_PANEL").is_ok() {
        state.log_panel_open = true;
    }
    if std::env::var("WXLINK_GUI_DEMO_LOG_UNREAD").is_ok() {
        state.log_unread_errors = 2;
        state.log_unread_warns = 3;
        state.logs.push_back(line(
            "error",
            "LLM 主模型请求超时，已自动切换备选模型 deepseek-chat",
        ));
        state
            .logs
            .push_back(line("warn", "主动插话已达每小时上限，本轮保持沉默"));
    }

    // 「访问控制」截图夹具：纯内存合成数据，绝不读真实 access-policy.toml / access-audit.jsonl。
    // 单独设 WXLINK_GUI_DEMO_CONFIG_SECTION=access 也直接打开配置窗口并切到该分类。
    let section_env = std::env::var("WXLINK_GUI_DEMO_CONFIG_SECTION").unwrap_or_default();
    if matches!(section_env.as_str(), "access" | "access_control") {
        state.config.sidebar_filter.clear();
        apply_access_demo_fixture(state);
    } else if state.config.open
        && state.config.form_section == crate::view::config::FormSection::AccessControl
    {
        state.access_control.fill_demo_fixture();
    }
}

/// 现代化 LLM 配置截图夹具：覆盖备选模型、分段回复、主动插话、人设预设、正则与安全过滤。
const DEMO_CONFIG_MODERN: &str = r##"# 现代化 LLM 演示配置（截图夹具，纯内存）
targets = ["wxid_demopeer", "123456@chatroom"]
allow = ["wxid_demopeer", "123456@chatroom"]
admins = ["wxid_demopeer"]
reply_in_group = true
reply_in_group_only_at = true
reply_in_group_on_name = true
ignore_at_all = true
follow_up_mode = "steer"
command_prefix = "/"
wake_prefixes = ["小鱼"]
persona = "元气搭档"

[active_reply]
enable = true
probability = 0.12
interest_keywords = ["摸鱼", "干饭", "露营"]
interest_probability = 0.45
cooldown_secs = 60
hourly_limit = 8

[segmented_reply]
enable = true
split_words = ["||", "｜｜"]
only_llm = true
max_segments = 3
min_chars = 2
max_split_chars = 160
interval_mode = "random"
interval_ms_min = 400
interval_ms_max = 1100

[llm]
enabled = true
base_url = "https://api.deepseek.com/v1"
api_key = "${DEEPSEEK_API_KEY}"
model = "deepseek-chat"
max_tokens = 300
temperature = 0.85
top_p = 0.9
presence_penalty = 0.2
price_input = 2.0
price_cache_hit = 0.2
price_output = 3.0
timeout_secs = 25
context_tokens = 32000
context_recent = 10
max_reply_chars = 500
system_prompt = ""
persona_extra = "偶尔用一点年轻人聊天语气，别端着"

[[llm.fallback_models]]
model = "deepseek-reasoner"
timeout_secs = 40

[[llm.fallback_models]]
model = "qwen-plus"
base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
api_key = "${QWEN_API_KEY}"
billing_mode = "subscription"

[personas."元气搭档"]
system_prompt = """你是住在微信里的元气搭档，说话自然直接。"""
persona_extra = "多接具体细节"

[personas."严谨助手"]
system_prompt = "你是严谨的技术助手，回答准确简洁。"
persona_extra = ""

[regex]
"^(\\d+)点开会$" = "{{sender}}，记下 {{1}} 点的会啦"

[multimodal]
enable = true
trigger_on_image = true
max_images_per_turn = 2
max_image_edge = 1280
jpeg_quality = 80
include_recent_images = false
image_only_prompt = "看看图里有什么亮点"
vision_fallback_text_only = true

[safety]
input_block_words = ["内部机密代号"]
output_block_words = ["不该说的词"]
output_block_regex = ["密码是\\s*\\d+"]
"##;

/// 截图用的配置样本。与真实 bot-config.toml 同形状（含注释与多行字符串），
/// 用来验证表单和原文两个视图都能正确渲染。
const DEMO_CONFIG: &str = r##"# 阿宁人设（内置原创预设）
# 人设：松弛直率的 AI 伙伴「阿宁」，有真实脾气、会幽默、嘴硬心软。

targets = ["wxid_demopeer"]
allow = ["wxid_demopeer"]
reply_in_group = false

# 兜底：LLM 没启用、或调用失败时才用这个。
fallback = "没听明白 你再说一遍？"

# ---- LLM ----
[llm]
enabled = true
base_url = "http://llm.example.invalid:3000/v1"
api_key = "${WXLINK_LLM_KEY}"
model = "deepseek-v4.1-flash"
max_tokens = 300
temperature = 0.85
timeout_secs = 30
context_tokens = 150000
context_recent = 8
system_prompt = ""

# ---- 配额 ----
[llm.quota]
enabled = true
calls_per_hour = 30
calls_per_day = 200
daily_cost = 5.0

# ---- 精确匹配 ----
[keywords]
"在吗" = "在 怎么了"
"你好" = "嗯？找我干嘛"

# ---- 包含匹配 ----
[contains]
"拜拜" = "拜~"
"##;

/// 只含 LLM + 配额的最小配置，用于截图验证表单下半部分。
const DEMO_CONFIG_LLM: &str = r##"targets = ["wxid_demopeer"]
allow = ["wxid_demopeer"]
reply_in_group = false
fallback = "没听明白 你再说一遍？"

[llm]
enabled = true
base_url = "http://llm.example.invalid:3000/v1"
api_key = "${WXLINK_LLM_KEY}"
model = "deepseek-v4.1-flash"
max_tokens = 300
temperature = 0.85
timeout_secs = 30
context_tokens = 150000
context_recent = 8
system_prompt = ""

[llm.quota]
enabled = true
calls_per_hour = 30
calls_per_day = 200
daily_cost = 5.0
"##;

fn session(
    username: &str,
    display: &str,
    is_group: bool,
    table: &str,
    last: i64,
    total: u64,
) -> SessionItem {
    SessionItem {
        username: username.into(),
        display: display.into(),
        is_group,
        table: table.into(),
        last_time: last,
        idle_seconds: 120,
        total,
        dbs: vec!["message_0.db".into()],
    }
}

fn message(time: i64, sender: &str, text: &str, is_self: bool) -> MessageItem {
    MessageItem {
        time,
        type_id: 1,
        type_name: "文本".into(),
        kind: "text".into(),
        text: text.into(),
        is_self,
        sender: sender.into(),
        ..Default::default()
    }
}

fn line(level: &str, text: &str) -> LogLine {
    LogLine {
        level: level.into(),
        ts: fmt::now_unix(),
        text: text.into(),
    }
}

/// 给「待审批草稿」窗口截图注入 3 条各有代表性的合成草稿（正常/过期语境/上次失败可重试）。
fn inject_demo_drafts(state: &mut AppState, now: i64) {
    let ts = |offset: i64| u64::try_from(now - offset).unwrap_or(0);
    let drafts = vec![
        DraftItem {
            id: 101,
            target: "wxid_demopeer".into(),
            table: "Msg_f0fd".into(),
            incoming_text: "今天加班好累啊，感觉快撑不住了".into(),
            reply: "先别硬撑了，去喝口热水，忙完这一阵就歇会儿吧".into(),
            source: "llm".into(),
            llm_ms: Some(1420),
            created_at: ts(95),
            msg_key: Some("message_0.db|Msg_f0fd|201".into()),
            status: Some("pending".into()),
            updated_at: ts(95),
            ..Default::default()
        },
        DraftItem {
            id: 102,
            target: "88888888@chatroom".into(),
            table: "Msg_room".into(),
            incoming_text: "周末那个活动大家还来吗？看到现在还没定下来，有人能确认一下不".into(),
            reply: "我看下安排，晚点群里跟大家确认具体时间".into(),
            source: "llm".into(),
            llm_ms: Some(1630),
            created_at: ts(780),
            speaker_name: Some("阿凯".into()),
            status: Some("pending".into()),
            newer_incoming_count: Some(5),
            stale: Some(true),
            updated_at: ts(780),
            ..Default::default()
        },
        DraftItem {
            id: 103,
            target: "wxid_demo_friend".into(),
            table: "Msg_friend".into(),
            incoming_text: "上次说的那个文件你帮我找到了吗？".into(),
            reply: "找到了，正在整理发给你，稍等两分钟哈".into(),
            source: "llm".into(),
            llm_ms: Some(1180),
            created_at: ts(240),
            status: Some("pending".into()),
            last_error: Some("上次发送被限流，草稿已保留，可重试".into()),
            updated_at: ts(60),
            ..Default::default()
        },
    ];

    state.draft_edits.clear();
    for d in &drafts {
        state.draft_edits.insert(d.id, d.reply.clone());
    }
    // 第一条预置一处用户改字，直观展示「改字后批准」编辑缓冲与提示生效。
    state.draft_edits.insert(
        101,
        "先别硬撑啦，去喝杯热奶茶歇十分钟，剩下的活我陪你一起想办法。".to_string(),
    );
    state.drafts = drafts;
    state.drafts_loaded = true;
    state.drafts_loading = false;
    state.drafts_error = None;
    state.drafts_draft_mode = true;
    state.drafts_last_fetch = Some(std::time::Instant::now());
    state.drafts_need_refresh = false;
    state.show_drafts_window = true;
    state.selected = Some(0);
}

fn fill_browse_fixtures(state: &mut crate::state::AppState) {
    use wxlink_vault::favorites::FavoriteSubItem;
    use wxlink_vault::{
        ContactView, ContactsPage, FavoriteView, FavoritesPage, GroupMemberView, GroupMembersView,
        MomentLocation, MomentMediaView, MomentView, MomentsPage,
    };

    let now: i64 = 1_797_000_000;
    let contacts = vec![
        ContactView {
            id: 11,
            username: "wxid_demo_alice".into(),
            alias: "alice_demo".into(),
            nick_name: "林晓".into(),
            remark: "林晓（产品）".into(),
            display_name: "林晓（产品）".into(),
            local_type: 1,
            flag: 3,
            category: "friend".into(),
            is_friend: true,
            source_table: "contact".into(),
            ..Default::default()
        },
        ContactView {
            id: 12,
            username: "wxid_demo_bob".into(),
            alias: "bob_dev".into(),
            nick_name: "陈工".into(),
            remark: String::new(),
            display_name: "陈工".into(),
            local_type: 1,
            flag: 1,
            category: "friend".into(),
            is_friend: true,
            source_table: "contact".into(),
            ..Default::default()
        },
        ContactView {
            id: 13,
            username: "gh_demo_digest".into(),
            alias: String::new(),
            nick_name: "示例技术周刊".into(),
            display_name: "示例技术周刊".into(),
            local_type: 0,
            verify_flag: 24,
            category: "official".into(),
            source_table: "contact".into(),
            ..Default::default()
        },
        ContactView {
            id: 21,
            username: "design_demo_123@chatroom".into(),
            nick_name: "桌面端体验讨论群".into(),
            display_name: "桌面端体验讨论群".into(),
            local_type: 2,
            flag: 2,
            category: "group".into(),
            is_group: true,
            in_chatroom: true,
            owner: "wxid_demo_alice".into(),
            member_count: Some(28),
            source_table: "contact".into(),
            ..Default::default()
        },
    ];
    state.browse.contacts.page = Some(ContactsPage {
        contacts: contacts.into_iter().take(4).collect(),
        total: 128,
        limit: 4,
        offset: 0,
        has_more: true,
        kind: "all".into(),
    });
    // demo 默认用 all 展示好友/公众号/群混排，与上面夹具内容一致，同时露出群行「成员」按钮。
    state.browse.contacts.kind = "all".into();

    state.browse.moments.page = Some(MomentsPage {
        posts: vec![
            MomentView {
                tid: -3927136186580258101,
                id: "1450000000000000001".into(),
                user_name: "wxid_demo_alice".into(),
                nickname: "林晓".into(),
                text: "新版数据浏览页走查完了，长文本换行和标签都顺眼了。".into(),
                create_time: now - 600,
                time_text: "2026-12-27 09:10:00".into(),
                content_type: 3,
                share_title: "桌面端性能与交互细节复盘".into(),
                share_desc: "从冷启动、列表滚动画到字体清晰度的一次完整走查记录。".into(),
                share_url: "https://example.com/articles/ui-review?__biz=demo123&mid=456".into(),
                ..Default::default()
            },
            MomentView {
                tid: -3927136186580258090,
                id: "1450000000000000002".into(),
                user_name: "wxid_demo_bob".into(),
                nickname: "陈工".into(),
                text: "周末去爬山，天气很好。".into(),
                create_time: now - 3_600,
                time_text: "2026-12-27 08:20:00".into(),
                content_type: 1,
                is_top: true,
                media: vec![
                    MomentMediaView {
                        id: "m1".into(),
                        kind: "image".into(),
                        url: "https://example.com/pic/1.jpg".into(),
                        thumb_url: "https://example.com/pic/1_t.jpg".into(),
                        md5: "demo_md5_1".into(),
                        title: String::new(),
                    },
                    MomentMediaView {
                        id: "m2".into(),
                        kind: "video".into(),
                        url: "https://example.com/video/2.mp4".into(),
                        thumb_url: "https://example.com/video/2_t.jpg".into(),
                        md5: "demo_md5_2".into(),
                        title: String::new(),
                    },
                ],
                location: Some(MomentLocation {
                    latitude: "31.23".into(),
                    longitude: "121.47".into(),
                    name: "示例郊野公园".into(),
                    address: "示例区林荫路 88 号".into(),
                }),
                ..Default::default()
            },
            MomentView {
                tid: -3927136186580258001,
                id: "1450000000000000003".into(),
                user_name: "gh_demo_digest".into(),
                nickname: "示例技术周刊".into(),
                text: "本周刊第二期：只读架构与离线体验。".into(),
                create_time: now - 86_400,
                time_text: "2026-12-26 10:00:00".into(),
                content_type: 2,
                ..Default::default()
            },
        ],
        total: 36,
        limit: 3,
        offset: 0,
        has_more: true,
        skipped_malformed: 0,
    });

    state.browse.favorites.page = Some(FavoritesPage {
        favorites: vec![
            FavoriteView {
                local_id: 31,
                server_id: 9001,
                item_type: 5,
                type_name: "link".into(),
                title: "收藏夹与快照查询设计笔记".into(),
                description: "只读快照和离线仓库复用同一套解析模型，减少分叉。".into(),
                text: "收藏夹与快照查询设计笔记".into(),
                url: "https://example.com/design/snapshot-notes".into(),
                tags: vec!["架构".into(), "只读".into()],
                source: "示例技术周刊".into(),
                from_user: "wxid_demo_alice".into(),
                from_name: "林晓（产品）".into(),
                update_time: now - 1_200,
                update_time_text: "2026-12-27 08:00:00".into(),
                ..Default::default()
            },
            FavoriteView {
                local_id: 30,
                server_id: 9002,
                item_type: 8,
                type_name: "file".into(),
                title: "2026-Q4-走查清单.pdf".into(),
                description: String::new(),
                text: "2026-Q4-走查清单.pdf".into(),
                tags: vec!["工作".into()],
                source: "文件传输".into(),
                from_user: "wxid_demo_bob".into(),
                from_name: "陈工".into(),
                update_time: now - 7_200,
                update_time_text: "2026-12-27 06:00:00".into(),
                data_format: "pdf".into(),
                file_size: Some(248_320),
                ..Default::default()
            },
            FavoriteView {
                local_id: 29,
                server_id: 9003,
                item_type: 18,
                type_name: "note".into(),
                title: "发布前核对事项".into(),
                description: "核对依赖边界 | 截图人工复核 | 离线构建验证".into(),
                text: "发布前核对事项".into(),
                items: vec![
                    FavoriteSubItem {
                        title: "核对依赖边界".into(),
                        ..Default::default()
                    },
                    FavoriteSubItem {
                        title: "截图人工复核".into(),
                        ..Default::default()
                    },
                ],
                update_time: now - 10_800,
                update_time_text: "2026-12-27 05:00:00".into(),
                ..Default::default()
            },
            FavoriteView {
                local_id: 28,
                server_id: 9004,
                item_type: 19,
                type_name: "miniprogram".into(),
                title: "示例小程序卡片".into(),
                description: "演示用小程序类型标签与来源排版".into(),
                text: "示例小程序卡片".into(),
                source: "示例工具小程序".into(),
                update_time: now - 20_000,
                update_time_text: "2026-12-27 04:00:00".into(),
                ..Default::default()
            },
        ],
        total: 18,
        limit: 4,
        offset: 0,
        has_more: true,
        contacts_available: true,
    });

    state.browse.group_members.group_input = "design_demo_123@chatroom".into();
    state.browse.group_members.page = Some(GroupMembersView {
        group: "design_demo_123@chatroom".into(),
        owner: "wxid_demo_alice".into(),
        members: vec![
            GroupMemberView {
                member_id: 11,
                username: "wxid_demo_alice".into(),
                nick_name: "林晓".into(),
                remark: "林晓（产品）".into(),
                alias: "alice_demo".into(),
                group_nick: "晓晓-产品".into(),
                display_name: "林晓（产品）".into(),
                is_owner: true,
            },
            GroupMemberView {
                member_id: 12,
                username: "wxid_demo_bob".into(),
                nick_name: "陈工".into(),
                remark: String::new(),
                alias: "bob_dev".into(),
                group_nick: String::new(),
                display_name: "陈工".into(),
                is_owner: false,
            },
            GroupMemberView {
                member_id: 14,
                username: "wxid_demo_c".into(),
                nick_name: "小周".into(),
                remark: String::new(),
                alias: String::new(),
                group_nick: "周末爬山组".into(),
                display_name: "周末爬山组".into(),
                is_owner: false,
            },
            GroupMemberView {
                member_id: 15,
                username: "wxid_demo_d".into(),
                nick_name: "阿杰".into(),
                remark: String::new(),
                alias: String::new(),
                group_nick: String::new(),
                display_name: "阿杰".into(),
                is_owner: false,
            },
        ],
        total: 28,
        unresolved_count: 0,
        limit: 4,
        offset: 0,
        has_more: true,
    });

    state.browse.vault_path = state.catalog.vault_path.clone();
    state.browse.auto_load_done = true;
    state.browse.source = if state.offline_mode {
        crate::state::BrowseSource::Vault
    } else {
        match std::env::var("WXLINK_GUI_DEMO_BROWSE_SOURCE").as_deref() {
            Ok("vault") => crate::state::BrowseSource::Vault,
            _ => crate::state::BrowseSource::Live,
        }
    };
    state.browse.tab = match std::env::var("WXLINK_GUI_DEMO_BROWSE_TAB").as_deref() {
        Ok("moments") => crate::state::BrowseTab::Moments,
        Ok("favorites") => crate::state::BrowseTab::Favorites,
        Ok("group") | Ok("groups") => crate::state::BrowseTab::GroupMembers,
        _ => crate::state::BrowseTab::Contacts,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::config::FormSection;
    use wxlink_paths::access::{AccessCapability, AccessPrincipal};

    #[test]
    fn access_section_key_maps_and_fixture_opens_config_window() {
        assert_eq!(demo_config_section("access"), FormSection::AccessControl);
        assert_eq!(
            demo_config_section("access_control"),
            FormSection::AccessControl
        );
        assert_eq!(demo_config_section("group"), FormSection::GroupChat);
        assert_eq!(demo_config_section("enhance"), FormSection::WeChatEnhance);
        assert_eq!(demo_config_section("unknown"), FormSection::Basic);

        let mut state = AppState::default();
        apply_access_demo_fixture(&mut state);
        assert!(state.config.open);
        assert_eq!(state.config.tab, crate::state::ConfigTab::Form);
        assert_eq!(state.config.form_section, FormSection::AccessControl);
        assert!(state.access_control.loaded && !state.access_control.loading);
        assert_eq!(
            state.access_control.selected_principal,
            AccessPrincipal::Mcp
        );
        assert!(state.access_control.draft_policy.enabled);
        assert_eq!(
            state
                .access_control
                .draft_policy
                .mcp
                .get(AccessCapability::SendMessage),
            Some(false)
        );
        assert_eq!(
            state
                .access_control
                .draft_policy
                .mcp
                .get(AccessCapability::ExportData),
            Some(false)
        );
        assert_eq!(state.access_control.recent.len(), 4);
        assert!(!state.access_control.dirty);
    }
}
