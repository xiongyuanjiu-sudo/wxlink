//! 顶栏「进程与读取控制」面板的状态机与响应处理。
//!
//! # 为什么不在这里自动注入
//!
//! 切到 `resident_payload`（注入读取实验）时，面板只向 engine 请求更换后端引用；
//! engine 的该操作本身也不执行 SQL。因此切换成功后这里**绝不**自动往
//! `engine_follow_up` 塞 `Read` / `Sessions`，必须等用户显式点击「执行一次读取测试」
//! 或「重读」，后端才会按需注入。切回 `readonly_snapshot`（零注入解密快照）则立即
//! 自动刷新会话与当前会话消息，让界面马上回到新链路的数据。

use serde_json::Value;

use super::AppState;
use crate::dto::StatusData;
use crate::net::Cmd;

#[derive(Debug, Clone)]
pub struct EnginePanelState {
    pub open: bool,
    pub refresh_busy: bool,
    pub mode_busy: bool,
    pub stop_busy: bool,
    /// 面板内嵌的「确认停止后台引擎」二次确认区是否展开。
    pub confirm_stop: bool,
    /// 面板内嵌的「确认启用注入读取」二次确认区是否展开。
    pub confirm_inject: bool,
    /// 切到注入读取时是否一并开启常驻开关（避免注入后端因 resident=false 拒绝读取）。
    pub enable_resident_with_inject: bool,
    pub last_notice: Option<EnginePanelNotice>,
    /// 面板「执行一次读取测试」发出后尚未回包的请求 id。
    /// 普通 30 秒轮询/选会话请求不放进这里，避免后台刷新误写面板通知。
    pub test_pending_ids: Vec<u64>,
    pub test_errors: Vec<String>,
    pub test_notes: Vec<String>,
    /// 当前 `config.saving` 是否由引擎面板「注入设置」发起（用于区分配置编辑器保存与面板注入设置保存）。
    pub inject_cfg_saving: bool,
}

impl Default for EnginePanelState {
    fn default() -> Self {
        Self {
            open: false,
            refresh_busy: false,
            mode_busy: false,
            stop_busy: false,
            confirm_stop: false,
            confirm_inject: false,
            enable_resident_with_inject: true,
            last_notice: None,
            test_pending_ids: Vec::new(),
            test_errors: Vec::new(),
            test_notes: Vec::new(),
            inject_cfg_saving: false,
        }
    }
}

impl EnginePanelState {
    pub fn set_notice(&mut self, ok: bool, text: impl Into<String>) {
        self.last_notice = Some(if ok {
            EnginePanelNotice::ok(text)
        } else {
            EnginePanelNotice::err(text)
        });
    }

    pub fn read_test_busy(&self) -> bool {
        !self.test_pending_ids.is_empty()
    }

    pub fn begin_inject_cfg_save(&mut self) {
        self.inject_cfg_saving = true;
        self.set_notice(true, "正在保存注入设置到 bot-config.toml 并等待热重载…");
    }
}

impl AppState {
    /// 注入设置保存回包收尾：成功才说「已保存」并补一次 `Status`；失败/冲突提示未生效并异步重读磁盘真实配置复位表单。
    pub fn finish_inject_cfg_save(&mut self, saved_ok: bool, detail: &str) {
        if !self.engine_panel.inject_cfg_saving {
            return;
        }
        self.engine_panel.inject_cfg_saving = false;
        self.config.saving = false;
        if saved_ok {
            self.config.conflict = None;
            self.engine_follow_up.push(Cmd::Status);
            self.engine_panel.set_notice(
                true,
                "注入设置已保存并触发热重载，下方常驻/方式状态以实时轮询结果为准。",
            );
        } else {
            self.config.dirty = false;
            self.config.loading = true;
            self.engine_follow_up.push(Cmd::ConfigGet);
            self.engine_panel.set_notice(
                false,
                format!("注入设置未生效：{detail}（正在重新加载磁盘真实配置）"),
            );
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EnginePanelNotice {
    pub ok: bool,
    pub text: String,
}

impl EnginePanelNotice {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            ok: true,
            text: text.into(),
        }
    }

    pub fn err(text: impl Into<String>) -> Self {
        Self {
            ok: false,
            text: text.into(),
        }
    }
}

impl AppState {
    pub fn start_engine_refresh(&mut self) {
        if self.engine_panel.refresh_busy || !self.conn.is_connected() {
            return;
        }
        self.engine_panel.refresh_busy = true;
        self.engine_panel.last_notice = None;
    }

    pub fn start_read_mode_set(&mut self, target_mode: &str) {
        if self.engine_panel.mode_busy || !self.conn.is_connected() {
            return;
        }
        self.engine_panel.mode_busy = true;
        self.engine_panel.last_notice = None;
        if target_mode != "resident_payload" {
            self.engine_panel.confirm_inject = false;
        }
    }

    pub fn ask_stop_engine(&mut self) {
        if self.conn.is_connected() && !self.engine_panel.stop_busy {
            self.engine_panel.confirm_stop = true;
        }
    }

    pub fn cancel_stop_engine(&mut self) {
        self.engine_panel.confirm_stop = false;
    }

    pub fn start_stop_engine(&mut self) {
        if self.engine_panel.stop_busy || !self.conn.is_connected() {
            return;
        }
        self.engine_panel.stop_busy = true;
        self.engine_panel.confirm_stop = false;
        self.engine_panel.last_notice = None;
    }

    pub fn apply_stop_engine_ok(&mut self, _data: &Value) {
        self.engine_panel.stop_busy = false;
        self.engine_panel.confirm_stop = false;
        self.engine_follow_up.clear();
        let text = "已请求后台 engine 正常退出。停止后 GUI 不会自动拉起它；需要恢复时点下方「重连 engine」。".to_string();
        self.log("info", text.clone());
        self.engine_panel.set_notice(true, text);
    }

    /// 网络句柄已断开（请求根本没发出去）时复位 busy，防止按钮永久灰死。
    pub fn reset_engine_panel_busy_on_send_failure(&mut self, cmd: &Cmd) {
        match cmd {
            Cmd::EngineRefresh => self.engine_panel.refresh_busy = false,
            Cmd::ReadModeSet { .. } => self.engine_panel.mode_busy = false,
            Cmd::Shutdown => self.engine_panel.stop_busy = false,
            _ => {}
        }
    }

    pub fn reset_engine_panel_on_disconnect(&mut self) {
        self.engine_panel.refresh_busy = false;
        self.engine_panel.mode_busy = false;
        self.engine_panel.stop_busy = false;
        self.engine_panel.confirm_stop = false;
        if self.engine_panel.read_test_busy() {
            self.engine_panel
                .set_notice(false, "连接已断开，本次读取测试未完成");
        }
        self.engine_panel.test_pending_ids.clear();
        self.engine_panel.test_errors.clear();
        self.engine_panel.test_notes.clear();
        self.engine_follow_up.clear();
    }

    /// 登记「执行一次读取测试」实际已发出的请求 id；未发出的部分由 `note_read_test_abandoned` 或这里直接失败反馈。
    pub fn begin_read_test(&mut self, sent_ids: Vec<u64>, unsent_count: usize) {
        self.engine_panel.test_pending_ids = sent_ids;
        self.engine_panel.test_errors.clear();
        self.engine_panel.test_notes.clear();
        if unsent_count > 0 {
            self.engine_panel.test_errors.push(format!(
                "{unsent_count} 个请求未能发出（engine 通道不可用）"
            ));
        }
        if self.engine_panel.test_pending_ids.is_empty() {
            let detail = self.engine_panel.test_errors.join("；");
            self.engine_panel
                .set_notice(false, format!("读取测试未能开始：{detail}"));
            self.engine_panel.test_errors.clear();
            return;
        }
        self.engine_panel
            .set_notice(true, "正在执行一次读取测试（注入模式会按需加载 payload）…");
    }

    /// 若 `id` 属于面板测试请求则吸收结果并返回 true；普通查询请求返回 false 不受影响。
    pub fn note_read_test_response(
        &mut self,
        id: u64,
        cmd: &Cmd,
        ok: bool,
        data: &Value,
        error: Option<&wxlink_ipc::proto::ErrorInfo>,
    ) -> bool {
        let Some(pos) = self
            .engine_panel
            .test_pending_ids
            .iter()
            .position(|&x| x == id)
        else {
            return false;
        };
        self.engine_panel.test_pending_ids.remove(pos);
        let label = match cmd {
            Cmd::Sessions { .. } => "会话列表",
            Cmd::Read { .. } => "消息读取",
            _ => "查询",
        };
        if ok {
            let n = match cmd {
                Cmd::Sessions { .. } => data
                    .get("sessions")
                    .and_then(Value::as_array)
                    .map(|a| a.len()),
                Cmd::Read { .. } => data
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(|a| a.len()),
                _ => None,
            };
            match n {
                Some(count) => self
                    .engine_panel
                    .test_notes
                    .push(format!("{label}返回 {count} 条")),
                None => self.engine_panel.test_notes.push(format!("{label}成功")),
            }
        } else {
            let detail = error
                .map(|e| format!("{}（{}）", e.message, e.code))
                .unwrap_or_else(|| "engine 未给出原因".to_string());
            self.engine_panel
                .test_errors
                .push(format!("{label}失败：{detail}"));
        }

        if !self.engine_panel.read_test_busy() {
            if self.engine_panel.test_errors.is_empty() {
                let text = format!("读取测试完成：{}", self.engine_panel.test_notes.join("、"));
                self.log("info", text.clone());
                self.engine_panel.set_notice(true, text);
            } else {
                let text = format!(
                    "读取测试未成功（{} 项）：{}",
                    self.engine_panel.test_errors.len(),
                    self.engine_panel.test_errors.join("；")
                );
                self.log("warn", text.clone());
                self.engine_panel.set_notice(false, text);
            }
            self.engine_panel.test_errors.clear();
            self.engine_panel.test_notes.clear();
        }
        true
    }

    /// 请求超时或被丢弃未收到 Response 时清理对应的测试跟踪，防测试按钮永久灰死。
    pub fn note_read_test_abandoned(&mut self, id: u64, cmd: &Cmd, reason: &str) -> bool {
        let Some(pos) = self
            .engine_panel
            .test_pending_ids
            .iter()
            .position(|&x| x == id)
        else {
            return false;
        };
        self.engine_panel.test_pending_ids.remove(pos);
        let label = if matches!(cmd, Cmd::Sessions { .. }) {
            "会话列表"
        } else {
            "消息读取"
        };
        self.engine_panel
            .test_errors
            .push(format!("{label}未返回：{reason}"));
        if !self.engine_panel.read_test_busy() {
            let text = format!(
                "读取测试未全部完成：{}",
                self.engine_panel.test_errors.join("；")
            );
            self.log("warn", text.clone());
            self.engine_panel.set_notice(false, text);
            self.engine_panel.test_errors.clear();
            self.engine_panel.test_notes.clear();
        }
        true
    }

    pub fn apply_engine_refresh_ok(&mut self, data: &Value) {
        self.engine_panel.refresh_busy = false;
        let st = data
            .get("status")
            .cloned()
            .and_then(|v| serde_json::from_value::<StatusData>(v).ok());
        if let Some(s) = st {
            self.status = Some(s);
        }
        let count = data
            .get("wechat_count")
            .and_then(Value::as_u64)
            .map(|n| n as u32)
            .or_else(|| self.status.as_ref().map(|s| s.wechat.process_count))
            .unwrap_or(0);
        let cost = data.get("cost_ms").and_then(Value::as_u64).unwrap_or(0);
        let injecting = self.status_or_default().read.injects;
        if count == 0 {
            let text = format!(
                "未检测到运行中的微信进程；缓存已清理（{cost} ms），请先启动并登录微信后再读取"
            );
            self.log("warn", text.clone());
            self.engine_panel.set_notice(false, text);
            return;
        }

        let text = if injecting {
            format!("已重新探测 {count} 个微信进程并刷新进程状态（{cost} ms）；注入模式下不自动重扫会话")
        } else {
            format!("已重新探测 {count} 个微信进程，清理旧解密快照并强制刷新会话（{cost} ms）")
        };
        self.log("info", text.clone());
        self.engine_panel.set_notice(true, text);

        // 解密快照模式下零注入，立即把会话列表和当前聊天拉新；注入实验模式下不自动发起查询。
        if !injecting {
            self.engine_follow_up.push(Cmd::Sessions {
                limit: 200,
                refresh: true,
            });
            self.push_current_chat_reload_if_safe();
        }
    }

    pub fn apply_read_mode_set_ok(&mut self, requested_mode: &str, data: &Value) {
        self.engine_panel.mode_busy = false;
        self.engine_panel.confirm_inject = false;
        let reply_mode = data
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or(requested_mode);
        let parsed_status = data
            .get("status")
            .cloned()
            .and_then(|v| serde_json::from_value::<StatusData>(v).ok());
        let status_parsed = parsed_status.is_some();
        if let Some(s) = parsed_status {
            self.status = Some(s);
        }
        if !status_parsed {
            self.engine_follow_up.push(Cmd::Status);
        }
        let inject_selected = reply_mode == "resident_payload"
            || reply_mode == "payload_resident_experimental"
            || data
                .get("injects")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            || self.status_or_default().read.is_inject_experimental();
        if inject_selected {
            let st = self.status_or_default();
            let resident_on = st
                .read
                .resident_enabled
                .or(st.resident.as_ref().map(|r| r.enabled))
                .unwrap_or(false);
            let bg_running = st.watch.running || st.bot.running;
            let mut text = if resident_on {
                "已切换为注入读取（常驻 payload 实验）。本次切换本身未执行 SQL 或注入，常驻开关已开启。".to_string()
            } else {
                "已切换为注入读取（常驻 payload 实验）。本次切换本身未执行 SQL 或注入；但当前常驻开关未开，执行查询前请先开启「启用常驻注入」。".to_string()
            };
            if bg_running {
                text.push_str("注意：当前监控或自动回复正在运行，它们的后台查询也会走注入后端！");
                self.log("warn", text.clone());
            } else {
                text.push_str("手动刷新会话/读取或点下方「执行一次读取测试」时才会发起注入查询。");
                self.log("warn", text.clone());
            }
            self.engine_panel.set_notice(true, text);
            // 故意不 push read/sessions：绝不因一次切换而立刻把 DLL 注入微信。
            return;
        }

        let wechat_running = self.status_or_default().wechat.running;
        if wechat_running {
            let text =
                "已切换为解密读取（本地数据库快照，零注入），正在刷新会话与当前聊天。".to_string();
            self.log("info", text.clone());
            self.engine_panel.set_notice(true, text);
            self.engine_follow_up.push(Cmd::Sessions {
                limit: 200,
                refresh: false,
            });
            self.push_current_chat_reload_if_safe();
        } else {
            let text = "已切换为解密读取（本地数据库快照，零注入）。当前未检测到微信进程，登录微信后点「刷新会话」即可读取。".to_string();
            self.log("info", text.clone());
            self.engine_panel.set_notice(true, text);
        }
    }

    pub fn apply_engine_panel_err(&mut self, cmd: &Cmd, code: &str, message: &str) {
        let label = match cmd {
            Cmd::EngineRefresh => {
                self.engine_panel.refresh_busy = false;
                "重新读取进程"
            }
            Cmd::ReadModeSet { .. } => {
                self.engine_panel.mode_busy = false;
                "切换读取方式"
            }
            Cmd::Shutdown => {
                self.engine_panel.stop_busy = false;
                "停止后台 engine"
            }
            _ => return,
        };
        let friendly = if message.contains("未知操作") || code == "proto_mismatch" {
            format!("{label}失败：当前运行的后台 engine 是旧版本，不支持此指令。请先结束旧的 wxlink-engine 进程并重连（让 GUI 拉起新版 engine）后再试。")
        } else {
            format!("{label}失败：{message}")
        };
        self.engine_panel.set_notice(false, friendly);
    }

    fn push_current_chat_reload_if_safe(&mut self) {
        if self.status_or_default().read.injects {
            return;
        }
        let current = self
            .current_session()
            .map(|s| (s.username.clone(), self.chat_limit));
        if let Some((target, limit)) = current {
            self.engine_follow_up.push(Cmd::Read { target, limit });
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::dto::SessionItem;
    use crate::net::NetEvent;
    use crate::state::ConnState;

    fn connected_state_with_session() -> AppState {
        AppState {
            conn: ConnState::Connected {
                version: "0.1.0".into(),
                proto: 1,
            },
            sessions: vec![SessionItem {
                username: "90000000012@chatroom".into(),
                display: "示例运动馆东店2群".into(),
                is_group: true,
                table: "Msg_abc".into(),
                last_time: 1,
                idle_seconds: 1,
                total: 4668,
                dbs: vec![],
            }],
            selected: Some(0),
            ..Default::default()
        }
    }

    fn apply_ok(st: &mut AppState, cmd: Cmd, data: Value) {
        let id = st.begin_request(cmd);
        st.apply(NetEvent::Response {
            id,
            ok: true,
            data: Some(data),
            error: None,
        });
    }

    #[test]
    fn engine_refresh_follows_up_with_sessions_and_current_chat_in_snapshot_mode() {
        let mut st = connected_state_with_session();
        st.start_engine_refresh();
        assert!(st.engine_panel.refresh_busy);

        apply_ok(
            &mut st,
            Cmd::EngineRefresh,
            json!({
                "ok": true,
                "wechat_count": 5,
                "cost_ms": 14,
                "snapshot_cache_invalidated": true,
                "status": {
                    "read": { "mode": "readonly_snapshot", "injects": false },
                    "wechat": { "running": true, "pid": 26884, "process_count": 5 }
                }
            }),
        );
        assert!(!st.engine_panel.refresh_busy);
        assert_eq!(
            st.engine_panel.last_notice.as_ref().map(|n| n.ok),
            Some(true)
        );
        assert_eq!(st.engine_follow_up.len(), 2);
        assert!(matches!(
            st.engine_follow_up[0],
            Cmd::Sessions { refresh: true, .. }
        ));
        assert!(matches!(
            &st.engine_follow_up[1],
            Cmd::Read { target, .. } if target == "90000000012@chatroom"
        ));
    }

    #[test]
    fn switching_to_inject_mode_never_auto_schedules_reads() {
        let mut st = connected_state_with_session();
        st.engine_panel.confirm_inject = true;
        st.start_read_mode_set("resident_payload");
        assert!(st.engine_panel.mode_busy);

        apply_ok(
            &mut st,
            Cmd::ReadModeSet {
                mode: "resident_payload".into(),
                resident: Some(true),
            },
            json!({
                "ok": true,
                "mode": "resident_payload",
                "previous_mode": "readonly_snapshot",
                "changed": true,
                "injects": true,
                "status": {
                    "read": {
                        "mode": "payload_resident_experimental",
                        "injects": true,
                        "stats": { "requests": 0, "injections": 0 }
                    }
                }
            }),
        );
        assert!(!st.engine_panel.mode_busy);
        assert!(!st.engine_panel.confirm_inject);
        assert!(
            st.engine_follow_up.is_empty(),
            "切到注入模式后绝不能自动排 Read/Sessions（那会立刻注入微信）: {:?}",
            st.engine_follow_up
        );
        assert!(st.status_or_default().read.injects);
        assert!(st
            .engine_panel
            .last_notice
            .as_ref()
            .unwrap()
            .text
            .contains("切换本身未执行"));

        // 注入模式下即使点了重新读取进程，成功后也不自动重读当前聊天/会话（避免自动注入）
        st.start_engine_refresh();
        apply_ok(
            &mut st,
            Cmd::EngineRefresh,
            json!({
                "wechat_count": 5,
                "status": { "read": { "mode": "payload_resident_experimental", "injects": true } }
            }),
        );
        assert!(st.engine_follow_up.is_empty());

        // 微信未运行时重读进程不显示绿色成功误导、也不自动发必失败的 Sessions
        apply_ok(
            &mut st,
            Cmd::EngineRefresh,
            json!({
                "wechat_count": 0,
                "status": {
                    "read": { "mode": "readonly_snapshot", "injects": false },
                    "wechat": { "running": false, "process_count": 0 }
                }
            }),
        );
        assert!(st.engine_follow_up.is_empty());
        assert!(!st.engine_panel.last_notice.as_ref().unwrap().ok);

        // 切回解密快照后：立即恢复自动刷新会话与聊天
        st.engine_follow_up.clear();
        apply_ok(
            &mut st,
            Cmd::ReadModeSet {
                mode: "readonly_snapshot".into(),
                resident: None,
            },
            json!({
                "mode": "readonly_snapshot",
                "status": {
                    "read": { "mode": "readonly_snapshot", "injects": false },
                    "wechat": { "running": true, "process_count": 5 }
                }
            }),
        );
        assert!(!st.status_or_default().read.injects);
        assert_eq!(st.engine_follow_up.len(), 2);
    }

    #[test]
    fn old_engine_unknown_op_gives_clear_restart_hint_and_resets_busy() {
        let mut st = connected_state_with_session();
        st.start_engine_refresh();
        let first_id = st.begin_request(Cmd::EngineRefresh);
        st.apply(NetEvent::Response {
            id: first_id,
            ok: false,
            data: None,
            error: Some(wxlink_ipc::proto::ErrorInfo::new(
                "bad_params",
                "未知操作: engine_refresh",
            )),
        });
        assert!(!st.engine_panel.refresh_busy);
        let text = &st.engine_panel.last_notice.as_ref().unwrap().text;
        assert!(text.contains("旧版本"), "旧 engine 要提示版本问题: {text}");
        assert!(!st.engine_panel.last_notice.as_ref().unwrap().ok);

        st.start_read_mode_set("resident_payload");
        st.apply(NetEvent::Disconnected {
            reason: "测试断线".into(),
        });
        assert!(!st.engine_panel.mode_busy);
        assert!(st.engine_follow_up.is_empty());
    }

    #[test]
    fn stop_engine_confirm_and_response_flow() {
        let mut st = connected_state_with_session();
        assert!(!st.engine_panel.confirm_stop);
        st.ask_stop_engine();
        assert!(st.engine_panel.confirm_stop);
        st.cancel_stop_engine();
        assert!(!st.engine_panel.confirm_stop);

        st.start_stop_engine();
        assert!(st.engine_panel.stop_busy);
        assert!(!st.engine_panel.confirm_stop);
        st.engine_follow_up.push(Cmd::Sessions {
            limit: 30,
            refresh: false,
        });

        apply_ok(
            &mut st,
            Cmd::Shutdown,
            json!({"ok": true, "stopping": true}),
        );
        assert!(!st.engine_panel.stop_busy);
        assert!(st.engine_follow_up.is_empty(), "停机成功不追加刷新查询");
        let notice = st.engine_panel.last_notice.as_ref().unwrap();
        assert!(notice.ok);
        assert!(notice.text.contains("不会自动拉起"));

        // 旧版 engine 不支持 shutdown 报错时 busy 复位且提示旧版本
        st.start_stop_engine();
        st.apply_engine_panel_err(&Cmd::Shutdown, "bad_params", "未知操作: shutdown");
        assert!(!st.engine_panel.stop_busy);
        let err_notice = st.engine_panel.last_notice.as_ref().unwrap();
        assert!(!err_notice.ok);
        assert!(err_notice.text.contains("旧版本"));
    }
}

#[cfg(test)]
mod read_test_feedback_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn read_test_results_aggregate_into_panel_notice_and_ignore_unrelated_ids() {
        let mut st = AppState::default();
        st.begin_read_test(vec![10, 11], 0);
        assert!(st.engine_panel.read_test_busy());
        assert!(st.note_read_test_response(
            10,
            &Cmd::Sessions {
                limit: 200,
                refresh: true
            },
            true,
            &json!({"sessions": [1, 2, 3]}),
            None
        ));

        let unrelated = st.note_read_test_response(
            999,
            &Cmd::Sessions {
                limit: 200,
                refresh: false,
            },
            false,
            &Value::Null,
            Some(&wxlink_ipc::proto::ErrorInfo::new("internal", "别覆盖")),
        );
        assert!(!unrelated);
        assert!(st.engine_panel.read_test_busy());

        let err = wxlink_ipc::proto::ErrorInfo::new("not_running", "微信没在运行");
        assert!(st.note_read_test_response(
            11,
            &Cmd::Read {
                target: "wxid_a".into(),
                limit: 30
            },
            false,
            &Value::Null,
            Some(&err),
        ));
        assert!(!st.engine_panel.read_test_busy());
        let notice = st.engine_panel.last_notice.as_ref().unwrap();
        assert!(!notice.ok);
        assert!(notice.text.contains("微信没在运行") && notice.text.contains("not_running"));

        st.begin_read_test(Vec::new(), 2);
        assert!(!st.engine_panel.read_test_busy());
        assert!(!st.engine_panel.last_notice.as_ref().unwrap().ok);

        st.begin_read_test(vec![13], 0);
        assert!(st.note_read_test_abandoned(
            13,
            &Cmd::Read {
                target: "wxid_a".into(),
                limit: 20
            },
            "超时未响应"
        ));
        assert!(!st.engine_panel.read_test_busy());
        assert!(st
            .engine_panel
            .last_notice
            .as_ref()
            .unwrap()
            .text
            .contains("超时未响应"));
    }

    #[test]
    fn read_mode_set_prefers_real_inject_flags_over_requested_string() {
        let mut st = AppState::default();
        st.apply_read_mode_set_ok(
            "resident_payload",
            &json!({
                "mode": "payload_resident_experimental",
                "injects": true,
                "status": {
                    "read": { "mode": "payload_resident_experimental", "injects": true, "resident_enabled": true },
                    "wechat": { "running": true },
                    "watch": { "running": true }
                }
            }),
        );
        let n = &st.engine_panel.last_notice.as_ref().unwrap().text;
        assert!(n.contains("监控或自动回复正在运行"), "{n}");
        assert!(!n.contains("已切换为解密读取"));

        let mut st2 = AppState::default();
        st2.apply_read_mode_set_ok(
            "resident_payload",
            &json!({ "mode": "payload_resident_experimental", "injects": true }),
        );
        assert!(
            st2.status_or_default().read.is_snapshot(),
            "status 解析缺块时不应覆盖原有状态"
        );
        assert!(st2
            .engine_follow_up
            .iter()
            .any(|c| matches!(c, Cmd::Status)));
        assert!(!st2
            .engine_panel
            .last_notice
            .as_ref()
            .unwrap()
            .text
            .contains("已切换为解密读取"));

        st.engine_follow_up.clear();
        st.apply_read_mode_set_ok("readonly_snapshot", &json!({
            "mode": "readonly_snapshot",
            "injects": false,
            "status": { "read": { "mode": "readonly_snapshot", "injects": false }, "wechat": { "running": false } }
        }));
        assert!(st
            .engine_follow_up
            .iter()
            .all(|c| !matches!(c, Cmd::Sessions { .. } | Cmd::Read { .. })));
    }
}

#[cfg(test)]
mod inject_cfg_feedback_tests {
    use super::*;

    #[test]
    fn inject_cfg_save_notice_only_claims_saved_after_real_ok() {
        let mut st = AppState::default();
        st.engine_panel.begin_inject_cfg_save();
        assert!(st.engine_panel.inject_cfg_saving);
        assert!(st
            .engine_panel
            .last_notice
            .as_ref()
            .unwrap()
            .text
            .contains("正在保存"));

        st.finish_inject_cfg_save(false, "并发冲突未覆盖");
        assert!(!st.engine_panel.inject_cfg_saving);
        assert!(st
            .engine_follow_up
            .iter()
            .any(|c| matches!(c, Cmd::ConfigGet)));
        let n = &st.engine_panel.last_notice.as_ref().unwrap();
        assert!(!n.ok && n.text.contains("注入设置未生效") && !n.text.contains("已保存并"));

        st.engine_follow_up.clear();
        st.engine_panel.begin_inject_cfg_save();
        st.finish_inject_cfg_save(true, "");
        assert!(!st.engine_panel.inject_cfg_saving);
        assert!(st.engine_follow_up.iter().any(|c| matches!(c, Cmd::Status)));
        assert!(st.engine_panel.last_notice.as_ref().unwrap().ok);

        // 普通配置编辑器保存未打标记时不被面板逻辑改动通知
        let before = st.engine_panel.last_notice.clone();
        st.finish_inject_cfg_save(false, "普通配置保存失败");
        assert_eq!(st.engine_panel.last_notice, before);
    }
}
