//! 用 `docs/GUI-PROTOCOL.md` 里的真实 JSON 代码块直接反序列化线协议 DTO。
//!
//! 以前文档示例和 engine 实际发的字段各写各的（比如文档写 `reason: null` 而代码省略键、
//! 或文档漏写 `target`），只靠人工维护必然漂移。把契约文档示例和 DTO 放进同一个测试里，
//! 任何一边改了结构忘了同步另一边，CI 当场就红。

use serde_json::Value;
use wxlink_ipc::dto::{
    BotApproveParams, BotRejectParams, BotStatusDto, BotTestData, BotTestParams, DecisionEventDto,
    DraftDto, MessageEventDto, ShutdownData, ShutdownParams,
};

fn nth_json_block_after(doc: &str, anchor: &str, index: usize) -> (Value, String) {
    let pos = doc
        .find(anchor)
        .unwrap_or_else(|| panic!("GUI-PROTOCOL.md 缺少锚点文本：{anchor}"));
    let mut rest = &doc[pos + anchor.len()..];
    let mut block_str = String::new();
    for _ in 0..=index {
        let start = rest
            .find("```json")
            .unwrap_or_else(|| panic!("锚点 {anchor} 后找不到第 {index} 个 ```json 代码块"));
        let after_open = &rest[start + "```json".len()..];
        let end = after_open.find("```").expect("json 代码块缺少结束 ```");
        block_str = after_open[..end].trim().to_string();
        rest = &after_open[end + 3..];
    }
    let value: Value = serde_json::from_str(&block_str)
        .unwrap_or_else(|e| panic!("锚点 {anchor} 的 JSON 示例不是合法 JSON: {e}\n{block_str}"));
    (value, block_str)
}

#[test]
fn message_event_doc_example_matches_dto() {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/GUI-PROTOCOL.md"
    ));
    let (raw, text) = nth_json_block_after(doc, "监视线程收到新消息。", 0);
    for key in [
        "msg_key",
        "conversation_id",
        "is_group",
        "at_users",
        "quote_text",
    ] {
        assert!(
            raw.get(key).is_some(),
            "message 文档示例必须显式包含字段 {key}（可给 null）：{text}"
        );
    }
    let dto: MessageEventDto =
        serde_json::from_value(raw).expect("message 示例应能反序列化为 MessageEventDto");
    assert_eq!(dto.db, "message_0.db");
    assert_eq!(dto.msg_key.as_deref(), Some("message_0.db|Msg_xxx|20245"));
    assert_eq!(dto.is_group, Some(false));
}

#[test]
fn decision_doc_example_has_fixed_nullable_keys_and_matches_dto() {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/GUI-PROTOCOL.md"
    ));
    let (raw, text) = nth_json_block_after(doc, "### decision", 0);
    for key in ["target", "reason", "seq", "db", "local_id", "msg_key"] {
        assert!(
            raw.get(key).is_some(),
            "decision 文档示例必须显式包含固定键 {key}（不适用给 null）：{text}"
        );
    }
    let dto: DecisionEventDto =
        serde_json::from_value(raw).expect("decision 示例应能反序列化为 DecisionEventDto");
    assert_eq!(dto.action.as_deref(), Some("replied"));
    assert_eq!(dto.msg_key.as_deref(), Some("message_0.db|Msg_xxx|20245"));
}

#[test]
fn skipped_decision_failure_payload_matches_dto_and_doc_semantics() {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/GUI-PROTOCOL.md"
    ));
    assert!(
        doc.contains("`skipped` 的 `source` 固定为 `none`"),
        "契约文档须说明 skipped 的 source 固定 none、原因在 reason"
    );
    assert!(
        doc.contains("模型调用失败但未配置兜底"),
        "契约文档须说明模型失败无兜底仍以 skipped + failure 发出"
    );

    let dto: DecisionEventDto = serde_json::from_value(serde_json::json!({
        "table": "Msg_xxx", "text": "在吗", "action": "skipped", "source": "none",
        "reason": "模型调用失败（网络连接：连接被中止/重置），未配置兜底，本轮保持沉默",
        "target": null, "reply": null, "llm_ms": null, "seq": null,
        "db": "message_0.db", "local_id": "20245", "msg_key": "message_0.db|Msg_xxx|20245",
        "failure": {"kind": "network", "message": "连接被中止/重置"}
    }))
    .expect("skipped 决策携带 failure 字段必须能反序列化为 DecisionEventDto");
    assert_eq!(dto.action.as_deref(), Some("skipped"));
    assert_eq!(dto.source.as_deref(), Some("none"));
    let failure = dto
        .failure
        .expect("模型失败无兜底的 skipped 决策必须保留 failure");
    assert_eq!(failure.kind, "network");
    assert_eq!(failure.message, "连接被中止/重置");
}

#[test]
fn bot_status_doc_example_matches_dto_with_source_health() {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/GUI-PROTOCOL.md"
    ));
    let (raw, _) = nth_json_block_after(doc, "`bot_status` 参数：无，返回：", 0);
    let dto: BotStatusDto =
        serde_json::from_value(raw.clone()).expect("bot_status 示例应能反序列化为 BotStatusDto");
    assert!(dto.running);
    assert!(dto.live);
    assert!(
        dto.source.is_some(),
        "bot_status 示例必须带 source 输入源健康对象"
    );
    assert!(
        raw.get("llm_metrics")
            .and_then(|v| v.get("prompt_tokens"))
            .and_then(Value::as_u64)
            .is_some(),
        "bot_status 示例必须带 llm_metrics.prompt_tokens"
    );
    let metrics = dto
        .llm_metrics
        .as_ref()
        .expect("BotStatusDto 应解析出 llm_metrics");
    assert_eq!(metrics.fallback_models, vec!["backup-model"]);
    assert_eq!(metrics.failover_count, 1);
}

#[test]
fn bot_test_doc_params_and_response_examples_match_dtos() {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/GUI-PROTOCOL.md"
    ));
    let (params_raw, _) =
        nth_json_block_after(doc, "### `bot_test`（沙盒试算，绝不向微信发消息）", 0);
    let params: BotTestParams =
        serde_json::from_value(params_raw).expect("bot_test 参数示例应符合 BotTestParams");
    assert_eq!(params.text, "在吗");
    assert_eq!(params.mode.as_deref(), Some("context_only"));
    assert!(!params.include_images);

    let (resp_raw, _) =
        nth_json_block_after(doc, "### `bot_test`（沙盒试算，绝不向微信发消息）", 1);
    let data: BotTestData =
        serde_json::from_value(resp_raw).expect("bot_test 响应示例应符合 BotTestData");
    assert!(data.gate.is_some());
    assert_eq!(data.llm_enabled, Some(true));
    assert_eq!(data.messages_preview.len(), 2);
    assert_eq!(data.images_attached, 0);
    assert!(data.failure.is_none());
}

#[test]
fn draft_approve_and_reject_doc_examples_parse() {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/GUI-PROTOCOL.md"
    ));
    let (approve_raw, _) = nth_json_block_after(doc, "`bot_approve` 参数：", 0);
    let approve: BotApproveParams =
        serde_json::from_value(approve_raw).expect("bot_approve 参数示例合法");
    assert_eq!(approve.draft_id, 1);
    assert!(
        approve
            .edited_text
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty()),
        "文档示例里的 edited_text 必须是合法非空文本示例（空串会被服务端拒绝）"
    );

    let (reject_raw, _) = nth_json_block_after(doc, "`bot_reject` 参数：", 0);
    let reject: BotRejectParams =
        serde_json::from_value(reject_raw).expect("bot_reject 参数示例合法");
    assert_eq!(reject.draft_id, 1);
}

#[test]
fn draft_dto_supports_last_error_and_updated_at_defaults() {
    let minimal = serde_json::json!({ "id": 1, "target": "wxid_a", "reply": "hi" });
    let d: DraftDto = serde_json::from_value(minimal).unwrap();
    assert_eq!(d.last_error, None);
    assert_eq!(d.updated_at, 0);

    let with_err = serde_json::json!({
        "id": 2, "target": "wxid_b", "reply": "yo", "last_error": "上次失败原因", "updated_at": 1794000000u64
    });
    let d2: DraftDto = serde_json::from_value(with_err).unwrap();
    assert_eq!(d2.last_error.as_deref(), Some("上次失败原因"));
    assert_eq!(d2.updated_at, 1_794_000_000);
}

#[test]
fn bot_models_doc_examples_match_contract_shapes() {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/GUI-PROTOCOL.md"
    ));
    let (p_list, _) = nth_json_block_after(doc, "`bot_models` 参数示例（拉取模型列表）：", 0);
    assert_eq!(p_list["op"], "bot_models");
    assert_eq!(p_list["action"], "list_models");

    let (p_bal, _) = nth_json_block_after(doc, "`bot_models` 余额查询参数示例：", 0);
    assert_eq!(p_bal["action"], "balance");

    let (r_list, _) = nth_json_block_after(doc, "`list_models` 成功返回：", 0);
    assert_eq!(r_list["count"], 1);
    let m0 = &r_list["models"][0];
    assert_eq!(m0["id"], "deepseek-chat");
    assert!(m0.get("price_cache_hit").is_some() && m0.get("supports_vision_hint").is_some());

    let (r_bal, _) = nth_json_block_after(doc, "`balance` 成功返回：", 0);
    assert_eq!(r_bal["is_available"], true);
    assert_eq!(r_bal["balances"][0]["currency"], "CNY");
}

#[test]
fn bot_status_doc_billing_field_is_parsed_into_dto() {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/GUI-PROTOCOL.md"
    ));
    let (raw, _) = nth_json_block_after(doc, "`bot_status` 参数：无，返回：", 0);
    let dto: BotStatusDto =
        serde_json::from_value(raw).expect("带 billing 的 bot_status 示例应能解析为 DTO");
    let b = dto.billing.expect("示例应带 billing 字段");
    assert!(b.get("quota").is_some() && b.get("subscriptions").is_none());
}

#[test]
fn shutdown_doc_examples_match_dtos_and_op_contract() {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/GUI-PROTOCOL.md"
    ));
    assert!(wxlink_ipc::Op::parse("shutdown") == Some(wxlink_ipc::Op::Shutdown));
    assert!(!wxlink_ipc::Op::Shutdown.injects());
    assert!(!wxlink_ipc::Op::Shutdown.writes_wechat());
    assert!(!wxlink_ipc::Op::Shutdown.is_long_running());

    let (req_raw, _) = nth_json_block_after(doc, "## shutdown", 0);
    let req: wxlink_ipc::Request =
        serde_json::from_value(req_raw).expect("shutdown 请求信封可解析");
    assert_eq!(req.op, "shutdown");
    let params: ShutdownParams = req
        .decode_params()
        .expect("shutdown 参数符合 ShutdownParams");
    assert_eq!(params.expected_pid, Some(42584));
    assert_eq!(params.reason.as_deref(), Some("upgrade"));

    let (resp_raw, _) = nth_json_block_after(doc, "## shutdown", 1);
    let data: ShutdownData =
        serde_json::from_value(resp_raw).expect("shutdown 返回符合 ShutdownData");
    assert!(data.ok && data.stopping);
    assert_eq!(data.pid, 42584);
    assert_eq!(data.reason, "upgrade");
}

#[test]
fn recalls_doc_examples_match_envelope_and_item_shape() {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/GUI-PROTOCOL.md"
    ));
    assert_eq!(
        wxlink_ipc::Op::parse("recalls"),
        Some(wxlink_ipc::Op::Recalls)
    );
    assert!(!wxlink_ipc::Op::Recalls.injects());
    assert!(!wxlink_ipc::Op::Recalls.writes_wechat());

    let (req_raw, _) = nth_json_block_after(doc, "## recalls", 0);
    let req: wxlink_ipc::Request = serde_json::from_value(req_raw).expect("recalls 请求信封可解析");
    assert_eq!(req.op, "recalls");
    assert_eq!(
        req.params.get("mode").and_then(|v| v.as_str()),
        Some("archive")
    );

    let (resp_raw, _) = nth_json_block_after(doc, "## recalls", 1);
    assert_eq!(resp_raw["ok"], true);
    assert_eq!(resp_raw["mode"], "archive");
    assert!(resp_raw["external_available"].is_boolean());
    assert!(resp_raw["recall_guard"].is_object());
    assert!(resp_raw["recall_guard"]["running"].is_boolean());
    assert!(resp_raw["recall_guard"]["enabled"].is_boolean());
    assert!(resp_raw["recall_guard"]["installed"].is_boolean());
    assert!(resp_raw["ui_enhance"].is_object());
    let items = resp_raw["items"].as_array().expect("items 是数组");
    assert_eq!(items.len(), 1);
    let it = &items[0];
    for key in [
        "server_id",
        "tip_local_id",
        "tip_text",
        "session",
        "sender",
        "sender_wxid",
        "orig_kind",
        "orig_text",
        "orig_local_id",
        "orig_db",
        "source",
        "orig_media_path",
    ] {
        assert!(
            it.get(key).and_then(|v| v.as_str()).is_some(),
            "缺少字符串字段 {key}"
        );
    }
    assert!(it.get("orig_created_at").and_then(|v| v.as_i64()).is_some());
    assert!(it.get("recalled_at").and_then(|v| v.as_i64()).is_some());
}

#[test]
fn recall_guard_legacy_section_compatibility_documented() {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/GUI-PROTOCOL.md"
    ));
    let pos = doc
        .find("## config_get / config_set")
        .expect("缺少 config 章节");
    let end = doc[pos + 1..]
        .find("\n## ")
        .map(|e| pos + 1 + e)
        .unwrap_or(doc.len());
    let sec = &doc[pos..end];
    for needle in [
        "[recall_guard]",
        "deny_unknown_fields",
        "不再",
        "profile",
        "filter_session",
    ] {
        assert!(
            sec.contains(needle),
            "config 契约章节缺少旧 [recall_guard] 兼容说明: {needle}"
        );
    }
}

#[test]
fn profile_recall_ops_and_doc_examples_match_contract() {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/GUI-PROTOCOL.md"
    ));
    for (wire, variant) in [
        ("profile_recall_get", wxlink_ipc::Op::ProfileRecallGet),
        ("profile_recall_set", wxlink_ipc::Op::ProfileRecallSet),
    ] {
        assert_eq!(wxlink_ipc::Op::parse(wire), Some(variant));
        assert!(!variant.injects(), "{wire} 本身不在主线程同步注入");
        assert!(!variant.writes_wechat(), "{wire} 不向微信会话写消息");
        assert!(
            !variant.is_long_running(),
            "{wire} 本地文件/非阻塞调度快速返回"
        );
    }

    let (req_raw, _) = nth_json_block_after(doc, "## profile_recall_get", 0);
    let req: wxlink_ipc::Request =
        serde_json::from_value(req_raw).expect("profile_recall_get 请求信封可解析");
    assert_eq!(req.op, "profile_recall_get");
    assert_eq!(req.v, wxlink_ipc::PROTO_VERSION);

    let (resp_raw, _) = nth_json_block_after(doc, "## profile_recall_get", 1);
    assert_eq!(resp_raw["ok"], true);
    for key in ["path", "version", "text", "rev"] {
        assert!(
            resp_raw.get(key).and_then(|v| v.as_str()).is_some(),
            "profile_recall_get 返回缺少字符串字段 {key}"
        );
    }
    assert!(resp_raw["valid"].is_boolean());
    assert!(resp_raw["problems"].is_array());
    assert!(resp_raw["recall"]["all_sessions"].is_boolean());
    assert!(resp_raw["recall"]["heartbeat_timeout_ms"].is_u64());
    assert!(resp_raw["ui_enhance"]["show_seconds"].is_boolean());
    assert_eq!(resp_raw["ui_enhance"]["placement"], "beside_bubble");
    assert!(resp_raw["ui_enhance_status"].is_object());
    assert!(resp_raw["guard_status"]["installed"].is_boolean());

    let (sreq_raw, _) = nth_json_block_after(doc, "## profile_recall_set", 0);
    let sreq: wxlink_ipc::Request =
        serde_json::from_value(sreq_raw).expect("profile_recall_set 请求信封可解析");
    assert_eq!(sreq.op, "profile_recall_set");
    assert!(sreq.params.get("text").and_then(|v| v.as_str()).is_some());
    assert!(sreq.params.get("save").and_then(|v| v.as_bool()).is_some());

    let (sresp_raw, _) = nth_json_block_after(doc, "## profile_recall_set", 1);
    assert_eq!(sresp_raw["ok"], true);
    assert_eq!(sresp_raw["saved"], true);
    assert_eq!(sresp_raw["valid"], true);
    assert!(sresp_raw["problems"].is_array());
    assert!(sresp_raw["rev"].as_str().is_some());

    let pos = doc.find("## profile_recall_set").unwrap();
    let end = doc[pos + 1..]
        .find("\n## ")
        .map(|e| pos + 1 + e)
        .unwrap_or(doc.len());
    let sec = &doc[pos..end];
    for needle in [
        "all_sessions",
        "heartbeat_timeout_ms",
        "无人撤回",
        "心跳超时",
        "base_rev",
        "save: false",
        "save: true",
        "RVA",
        "策略键",
        "热重配",
        "自动卸载",
        "E8",
        "不自动循环重注",
        "ui_enhance",
        "show_seconds",
        "placement",
    ] {
        assert!(
            sec.contains(needle),
            "profile_recall_set 契约缺少关键说明: {needle}"
        );
    }
}

#[test]
fn extended_snapshot_read_ops_and_doc_examples_match_contract() {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/GUI-PROTOCOL.md"
    ));

    let err_pos = doc.find("## 错误码").expect("缺少错误码章节");
    let err_end = doc[err_pos + 1..]
        .find("\n## ")
        .map(|rel| err_pos + 1 + rel)
        .unwrap_or(doc.len());
    let err_table = &doc[err_pos..err_end];
    for code in [
        "bad_params",
        "group_not_found",
        "snapshot_unavailable",
        "schema_invalid",
        "database_error",
    ] {
        assert!(
            err_table.contains(&format!("`{code}`")),
            "错误码表必须收录扩展读取错误码 {code}"
        );
    }

    for (wire, variant) in [
        ("contacts", wxlink_ipc::Op::Contacts),
        ("moments", wxlink_ipc::Op::Moments),
        ("favorites", wxlink_ipc::Op::Favorites),
        ("group_members", wxlink_ipc::Op::GroupMembers),
    ] {
        assert_eq!(wxlink_ipc::Op::parse(wire), Some(variant));
        assert!(!variant.injects(), "{wire} 固定走零注入快照");
        assert!(!variant.writes_wechat(), "{wire} 不写微信");
        assert!(variant.is_long_running(), "{wire} 冷快照需提示忙碌");

        let heading = format!("## {wire}");
        let sec_pos = doc
            .find(&heading)
            .unwrap_or_else(|| panic!("缺少章节 {heading}"));
        let sec_end = doc[sec_pos + heading.len()..]
            .find("\n## ")
            .map(|rel| sec_pos + heading.len() + rel)
            .unwrap_or(doc.len());
        let section = &doc[sec_pos..sec_end];
        assert!(
            section.contains("readonly_snapshot") && section.contains("零注入"),
            "{heading} 必须说明零注入 readonly_snapshot 数据来源"
        );

        let (req_raw, _) = nth_json_block_after(doc, &heading, 0);
        let req: wxlink_ipc::Request =
            serde_json::from_value(req_raw).expect("请求示例必须是合法扁平 Request");
        assert_eq!(req.op, wire);
        assert_eq!(req.v, wxlink_ipc::PROTO_VERSION);
        assert!(req.id > 0);
        for reserved in ["id", "v", "op"] {
            assert!(
                !req.params.contains_key(reserved),
                "params 不应嵌套信封键 {reserved}"
            );
        }

        let (resp_raw, _) = nth_json_block_after(doc, &heading, 1);
        assert_eq!(resp_raw["ok"], true, "{wire} 返回示例 data.ok 应为 true");
        assert_eq!(
            resp_raw["read_only"], true,
            "{wire} 返回示例应标 read_only=true"
        );
        assert_eq!(resp_raw["source"], "readonly_snapshot");
        assert!(resp_raw["total"].is_u64());
        assert!(resp_raw["returned"].is_u64());
        assert!(resp_raw["has_more"].is_boolean());
    }

    let (c_resp, _) = nth_json_block_after(doc, "## contacts", 1);
    let first_contact = &c_resp["contacts"][0];
    assert!(first_contact["username"].is_string());
    assert!(first_contact["category"].is_string());
    assert!(first_contact["is_friend"].is_boolean());
    assert!(first_contact["local_type"].is_i64());

    let (m_resp, _) = nth_json_block_after(doc, "## moments", 1);
    assert!(m_resp["skipped_malformed"].is_u64());
    assert!(
        m_resp["posts"][0]["tid"].as_i64().is_some_and(|t| t < 0),
        "moments 示例 tid 应如实展示真实库的有符号负数 i64"
    );

    let (f_resp, _) = nth_json_block_after(doc, "## favorites", 1);
    assert!(f_resp["contacts_available"].is_boolean());
    assert!(f_resp["favorites"][0]["parse_error"].is_boolean());

    let (g_resp, _) = nth_json_block_after(doc, "## group_members", 1);
    assert!(g_resp["unresolved_count"].is_u64());
    assert!(g_resp["members"][0]["group_nick"].is_string());
}

#[test]
fn access_policy_ops_and_doc_examples_match_contract() {
    let doc = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/GUI-PROTOCOL.md"
    ));

    let err_pos = doc.find("## 错误码").expect("缺少错误码章节");
    let err_end = doc[err_pos + 1..]
        .find("\n## ")
        .map(|rel| err_pos + 1 + rel)
        .unwrap_or(doc.len());
    let err_table = &doc[err_pos..err_end];
    for code in ["access_denied", "access_policy_broken"] {
        assert!(
            err_table.contains(&format!("`{code}`")),
            "错误码表必须收录访问控制错误码 {code}"
        );
    }

    for (wire, variant) in [
        ("access_policy_get", wxlink_ipc::Op::AccessPolicyGet),
        ("access_policy_set", wxlink_ipc::Op::AccessPolicySet),
    ] {
        assert_eq!(wxlink_ipc::Op::parse(wire), Some(variant));
        assert!(!variant.injects(), "{wire} 不注入");
        assert!(!variant.writes_wechat(), "{wire} 不写微信");
        assert!(!variant.is_long_running(), "{wire} 本地小文件读写快速返回");
    }

    let (get_req_raw, _) = nth_json_block_after(doc, "## access_policy_get", 0);
    let get_req: wxlink_ipc::Request =
        serde_json::from_value(get_req_raw).expect("access_policy_get 请求信封可解析");
    assert_eq!(get_req.op, "access_policy_get");
    assert_eq!(get_req.v, wxlink_ipc::PROTO_VERSION);
    assert!(get_req.id > 0);

    let (get_resp_raw, _) = nth_json_block_after(doc, "## access_policy_get", 1);
    assert_eq!(get_resp_raw["ok"], true);
    assert_eq!(get_resp_raw["exists"], true);
    assert_eq!(get_resp_raw["enabled"], true);
    assert_eq!(get_resp_raw["audit_enabled"], true);
    assert!(get_resp_raw["broken_error"].is_null());
    for key in ["path", "text", "rev"] {
        assert!(get_resp_raw[key].is_string(), "缺少字符串字段 {key}");
    }
    for principal in ["cli", "mcp", "gui", "other"] {
        let eff = &get_resp_raw["effective"][principal];
        for cap in [
            "read_chat",
            "read_contacts",
            "export_data",
            "send_message",
            "manage_config",
            "change_policy",
            "inject_ops",
            "process_control",
        ] {
            assert!(
                eff[cap].is_boolean(),
                "effective.{principal}.{cap} 应为布尔"
            );
        }
        assert_eq!(
            get_resp_raw["effective"][principal]["change_policy"],
            principal == "cli" || principal == "gui"
        );
    }
    let recent = get_resp_raw["recent"].as_array().expect("recent 应为数组");
    assert!(!recent.is_empty());
    for key in ["ts", "principal", "capability", "entry", "target", "code"] {
        assert!(recent[0][key].is_string(), "审计项缺少字符串字段 {key}");
    }
    assert!(recent[0]["allowed"].is_boolean());

    let (set_req_raw, _) = nth_json_block_after(doc, "## access_policy_set", 0);
    let set_req: wxlink_ipc::Request =
        serde_json::from_value(set_req_raw).expect("access_policy_set 请求信封可解析");
    assert_eq!(set_req.op, "access_policy_set");
    assert_eq!(set_req.v, wxlink_ipc::PROTO_VERSION);
    assert!(set_req
        .params
        .get("text")
        .and_then(|v| v.as_str())
        .is_some());
    assert!(set_req
        .params
        .get("save")
        .and_then(|v| v.as_bool())
        .is_some());
    assert!(set_req
        .params
        .get("base_rev")
        .and_then(|v| v.as_str())
        .is_some());

    let (set_resp_raw, _) = nth_json_block_after(doc, "## access_policy_set", 1);
    assert_eq!(set_resp_raw["ok"], true);
    assert_eq!(set_resp_raw["saved"], true);
    assert_eq!(set_resp_raw["valid"], true);
    assert_eq!(set_resp_raw["conflict"], false);
    assert_eq!(set_resp_raw["unchanged"], false);
    assert!(set_resp_raw["problems"].is_array());
    assert!(set_resp_raw["rev"].is_string());
    assert!(set_resp_raw["path"].is_string());

    let set_pos = doc.find("## access_policy_set").unwrap();
    let set_end = doc[set_pos + 1..]
        .find("\n## ")
        .map(|e| set_pos + 1 + e)
        .unwrap_or(doc.len());
    let set_sec = &doc[set_pos..set_end];
    for needle in [
        "change_policy",
        "base_rev",
        "save: false",
        "conflict",
        "access-policy.toml",
    ] {
        assert!(
            set_sec.contains(needle),
            "access_policy_set 契约缺少说明: {needle}"
        );
    }
}
