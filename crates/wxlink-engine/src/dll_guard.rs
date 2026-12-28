//! Weixin.dll 版本护栏：检测微信升级/文件变化，并暂停发送与自动回复。
//!
//! # 为什么需要它
//!
//! engine 是长驻进程，而微信会**在后台自动升级并重启**。
//! 升级之后：
//!
//! - 运行中的 `Weixin.dll` 对应另一套 RVA，旧 profile 的偏移全部失效；
//! - 继续发送轻则失败、重则把参数写进错误地址 —— 微信直接崩；
//! - bot / 监控还活着，会不停重试，日志被刷满，用户只看到「不回消息」。
//!
//! 底层注入前本来就会做「大小 + SHA256」精确校验并拒绝不匹配的版本，
//! 但那只在真正注入的那一刻发生，而且错误散落在每次调用里。
//! 这个护栏做三件事：
//!
//! 1. **提前发现**：定期比对当前 `Weixin.dll` 的指纹（pid / 路径 / 大小 / mtime），
//!    只有签名真的变了才重新算 SHA256（12MB 文件不必每秒读一遍）；
//! 2. **暂停危险动作**：发送直接返回带处理建议的错误，自动回复的消息全部跳过；
//! 3. **给出下一步**：status 里暴露暂停原因与操作指引（`wxlink doctor` / `wxlink adapt`）。
//!
//! # 为什么不直接杀 bot
//!
//! 暂停是**可恢复**的：用户把微信切回已验证版本、或者补上 profile 并重启 engine 后，
//! 不需要重新点一遍界面。所以这里是一个独立的闸门，而不是把 BotRuntime 丢掉。

use std::path::PathBuf;
use std::time::SystemTime;

use serde_json::{json, Value};

/// 当前 Weixin.dll 的观测快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DllSnapshot {
    pub pid: u32,
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub sha256: String,
}

/// 命中 profile 后提取的最小信息（不把整个 Profile 拖进护栏，方便单测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileMatch {
    pub version: String,
    /// `[global].verified` —— 发送全局偏移是否真机验证过。
    pub verified: bool,
    /// 发送链路所需字段是否齐全（`Profile::validate_send`）。
    pub send_ready: bool,
}

/// 查 profile 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookupResult {
    Found(ProfileMatch),
    /// 没有任何 profile 的 (size, sha256) 匹配。
    NotFound {
        known: Vec<String>,
    },
    /// profiles 目录/文件本身读不出来。
    Unavailable(String),
}

/// 暂停原因（给人看）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseInfo {
    pub code: &'static str,
    pub reason: String,
    pub guidance: String,
}

/// 状态切换事件（调用方据此打日志；steady state 返回 None）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardEvent {
    /// 首次确认 / 重新确认当前版本可用。
    Ready { version: String },
    /// 进入暂停（或暂停原因变化）。
    Paused {
        code: &'static str,
        reason: String,
        guidance: String,
    },
    /// 从暂停恢复。
    Resumed { from: Option<String>, to: String },
    /// Weixin.dll 暂时定位不到（微信启动中/安装损坏）。
    Missing { reason: String },
}

/// 护栏状态机。纯逻辑，不碰文件系统和进程（平台采集在 Engine 里做）。
#[derive(Debug, Default)]
pub struct DllGuard {
    known: Option<DllSnapshot>,
    pause: Option<PauseInfo>,
    profile: Option<ProfileMatch>,
    last_change: Option<String>,
    /// 上一次对外报告的暂停码，用来避免同一状态重复刷日志。
    last_reported: Option<&'static str>,
    evaluated: bool,
}

impl DllGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// 观察快照是否需要重新评估（指纹没变就不用重读 profiles / 重打日志）。
    pub fn needs_check(&self, snap: &DllSnapshot) -> bool {
        !self.evaluated || self.known.as_ref() != Some(snap)
    }

    /// 当前是否暂停。
    pub fn pause(&self) -> Option<&PauseInfo> {
        self.pause.as_ref()
    }

    /// 微信没在运行 / 枚举失败：不改变暂停状态（重启间隙很常见）。
    pub fn observe_no_wechat(&mut self) -> Option<GuardEvent> {
        None
    }

    /// 微信在跑但 Weixin.dll 找不到 / 读不了。
    pub fn observe_missing(&mut self, reason: String) -> Option<GuardEvent> {
        let code = "weixin_dll_missing";
        let guidance =
            "确认微信安装目录完整（Weixin.dll 存在）后重启微信；再运行 `wxlink doctor` 复查。";
        let changed = self.last_reported != Some(code) || self.pause.is_none();
        self.known = None;
        self.profile = None;
        self.evaluated = false;
        self.pause = Some(PauseInfo {
            code,
            reason: reason.clone(),
            guidance: guidance.to_string(),
        });
        if changed {
            self.last_reported = Some(code);
            Some(GuardEvent::Missing { reason })
        } else {
            None
        }
    }

    /// 用一次新的快照 + profile 查找结果更新状态。
    ///
    /// 调用方先用 [`Self::needs_check`] 判断是否需要调用；如果指纹没变，
    /// 这里会保持原状态并返回 None。
    pub fn observe(&mut self, snap: DllSnapshot, lookup: LookupResult) -> Option<GuardEvent> {
        if !self.needs_check(&snap) {
            return None;
        }

        let prev = self.known.replace(snap.clone());
        let prev_version = self.profile.as_ref().map(|m| m.version.clone());
        let was_paused = self.pause.is_some();
        self.evaluated = true;

        // 记录变化说明（给 status 展示）。首次观测不算「变化」。
        if let Some(p) = &prev {
            if p.sha256 != snap.sha256 || p.size != snap.size || p.path != snap.path {
                self.last_change = Some(format!(
                    "Weixin.dll 已变化：{} 字节 / sha256 {}… → {} 字节 / sha256 {}…",
                    p.size,
                    short_sha(&p.sha256),
                    snap.size,
                    short_sha(&snap.sha256)
                ));
            } else if p.pid != snap.pid {
                self.last_change = Some(format!(
                    "微信进程重启（pid {} → {}），Weixin.dll 未变化",
                    p.pid, snap.pid
                ));
            }
        }

        match lookup {
            LookupResult::Found(m) if m.verified && m.send_ready => {
                self.profile = Some(m.clone());
                self.pause = None;
                self.last_reported = None;
                if was_paused {
                    Some(GuardEvent::Resumed {
                        from: prev_version,
                        to: m.version,
                    })
                } else {
                    Some(GuardEvent::Ready { version: m.version })
                }
            }
            LookupResult::Found(m) => {
                let (code, reason, guidance) = if !m.send_ready {
                    (
                        "profile_incomplete",
                        format!(
                            "Weixin.dll 命中 profile {}，但该 profile 缺少发送链路所需偏移。发送与自动回复已暂停。",
                            m.version
                        ),
                        "运行 `wxlink doctor` 查看缺失字段；补全 profile（参考 docs/RVA-ADAPTATION.md）并重启 engine。"
                            .to_string(),
                    )
                } else {
                    (
                        "profile_unverified",
                        format!(
                            "Weixin.dll 命中 profile {}，但该 profile 的发送全局偏移尚未真机验证（[global].verified = false）。发送与自动回复已暂停。",
                            m.version
                        ),
                        "运行 `wxlink doctor` 体检；按 docs/RVA-ADAPTATION.md 实测发送、把该 profile 的 [global].verified 改为 true 后重启 engine（或把微信切回已验证版本）。"
                            .to_string(),
                    )
                };
                self.profile = Some(m);
                self.last_reported = Some(code);
                self.pause = Some(PauseInfo {
                    code,
                    reason: reason.clone(),
                    guidance: guidance.clone(),
                });
                Some(GuardEvent::Paused {
                    code,
                    reason,
                    guidance,
                })
            }
            LookupResult::NotFound { known } => {
                let code = "version_unmatched";
                let known_text = if known.is_empty() {
                    "（profiles 目录为空）".to_string()
                } else {
                    known.join(", ")
                };
                let reason = format!(
                    "Weixin.dll（{} 字节，sha256 {}…）不在已适配列表 [{known_text}] 内，可能是微信刚自动更新。发送与自动回复已暂停。",
                    snap.size,
                    short_sha(&snap.sha256)
                );
                let guidance = "先运行 `wxlink doctor` 确认；在新版 Weixin.dll 上运行 `wxlink adapt <Weixin.dll路径> --from profiles/<旧版本>.toml --out profiles/<新版本>.toml` 生成候选 profile，按 docs/RVA-ADAPTATION.md 实测验证后重启 engine。".to_string();
                self.profile = None;
                self.last_reported = Some(code);
                self.pause = Some(PauseInfo {
                    code,
                    reason: reason.clone(),
                    guidance: guidance.clone(),
                });
                Some(GuardEvent::Paused {
                    code,
                    reason,
                    guidance,
                })
            }
            LookupResult::Unavailable(err) => {
                let code = "profiles_unavailable";
                let reason =
                    format!("读取 profiles 失败，无法确认当前 Weixin.dll 是否受支持：{err}");
                let guidance = "检查 profiles/ 目录与 TOML 语法；修好后重启 engine。".to_string();
                self.profile = None;
                self.last_reported = Some(code);
                self.pause = Some(PauseInfo {
                    code,
                    reason: reason.clone(),
                    guidance: guidance.clone(),
                });
                Some(GuardEvent::Paused {
                    code,
                    reason,
                    guidance,
                })
            }
        }
    }

    /// status 里的 `dll_guard` 字段。形状固定（null 也保留键），客户端可安全解析。
    pub fn to_json(&self) -> Value {
        json!({
            "paused": self.pause.is_some(),
            "code": self.pause.as_ref().map(|p| p.code),
            "reason": self.pause.as_ref().map(|p| p.reason.clone()),
            "guidance": self.pause.as_ref().map(|p| p.guidance.clone()),
            "profile": match &self.profile {
                Some(m) => json!({
                    "version": m.version,
                    "verified": m.verified,
                    "send_ready": m.send_ready,
                }),
                None => Value::Null,
            },
            "dll": match &self.known {
                Some(s) => json!({
                    "pid": s.pid,
                    "path": s.path.display().to_string(),
                    "size": s.size,
                    "modified": s.modified.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()),
                    "sha256_prefix": short_sha(&s.sha256),
                }),
                None => Value::Null,
            },
            "last_change": self.last_change,
        })
    }
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(12).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(pid: u32, sha: &str, size: u64) -> DllSnapshot {
        DllSnapshot {
            pid,
            path: PathBuf::from(r"C:\Program Files\Tencent\Weixin\4.2.1.57\Weixin.dll"),
            size,
            modified: Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)),
            sha256: sha.to_string(),
        }
    }

    fn found(version: &str, verified: bool, send_ready: bool) -> LookupResult {
        LookupResult::Found(ProfileMatch {
            version: version.into(),
            verified,
            send_ready,
        })
    }

    #[test]
    fn verified_profile_is_ready_and_not_paused() {
        let mut g = DllGuard::new();
        let s = snap(100, "AAAA1111BBBB", 12);
        assert!(g.needs_check(&s));
        let ev = g.observe(s.clone(), found("4.2.1.57", true, true));
        assert!(matches!(ev, Some(GuardEvent::Ready { ref version }) if version == "4.2.1.57"));
        assert!(g.pause().is_none());
        assert!(!g.needs_check(&s), "同一指纹不重复评估");
        assert!(g.observe(s, found("4.2.1.57", true, true)).is_none());

        let j = g.to_json();
        assert_eq!(j["paused"], false);
        assert_eq!(j["profile"]["version"], "4.2.1.57");
        assert_eq!(j["profile"]["verified"], true);
        assert_eq!(j["dll"]["sha256_prefix"], "AAAA1111BBBB");
        assert!(j["code"].is_null());
        assert!(j["guidance"].is_null());
    }

    #[test]
    fn unmatched_dll_pauses_with_adapt_guidance() {
        let mut g = DllGuard::new();
        let ev = g.observe(
            snap(100, "DEADBEEF0000", 13),
            LookupResult::NotFound {
                known: vec!["4.2.1.57".into()],
            },
        );
        let Some(GuardEvent::Paused {
            code,
            reason,
            guidance,
        }) = ev
        else {
            panic!("应该进入暂停");
        };
        assert_eq!(code, "version_unmatched");
        assert!(reason.contains("4.2.1.57"), "{reason}");
        assert!(reason.contains("发送与自动回复已暂停"), "{reason}");
        assert!(guidance.contains("wxlink doctor"), "{guidance}");
        assert!(guidance.contains("wxlink adapt"), "{guidance}");
        assert!(guidance.contains("--from"), "{guidance}");
        let p = g.pause().expect("必须暂停");
        assert_eq!(p.code, "version_unmatched");
        assert!(g.to_json()["paused"].as_bool().unwrap());
    }

    #[test]
    fn unverified_profile_pauses_but_keeps_profile_info() {
        let mut g = DllGuard::new();
        let ev = g.observe(snap(1, "AAAA", 1), found("4.2.1.52", false, true));
        let Some(GuardEvent::Paused { code, .. }) = ev else {
            panic!("未验证 profile 必须暂停发送");
        };
        assert_eq!(code, "profile_unverified");
        let j = g.to_json();
        assert_eq!(j["paused"], true);
        assert_eq!(j["profile"]["verified"], false);
    }

    #[test]
    fn incomplete_send_fields_pauses_with_incomplete_code() {
        let mut g = DllGuard::new();
        let ev = g.observe(snap(1, "AAAA", 1), found("9.9.9.9", true, false));
        let Some(GuardEvent::Paused { code, .. }) = ev else {
            panic!("缺发送字段必须暂停");
        };
        assert_eq!(code, "profile_incomplete");
    }

    #[test]
    fn profiles_unavailable_pauses() {
        let mut g = DllGuard::new();
        let ev = g.observe(
            snap(1, "AAAA", 1),
            LookupResult::Unavailable("bad toml".into()),
        );
        let Some(GuardEvent::Paused { code, reason, .. }) = ev else {
            panic!("读不到 profiles 必须暂停");
        };
        assert_eq!(code, "profiles_unavailable");
        assert!(reason.contains("bad toml"));
    }

    #[test]
    fn upgrade_unmatched_then_fixed_profile_resumes() {
        let mut g = DllGuard::new();
        let old = snap(100, "AAAA", 12);
        g.observe(old, found("4.2.1.57", true, true));
        assert!(g.pause().is_none());

        // 微信自动升级：pid 与 dll 都变了
        let new = DllSnapshot {
            pid: 200,
            path: PathBuf::from(r"C:\Program Files\Tencent\Weixin\4.2.2.1\Weixin.dll"),
            size: 13,
            modified: Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000)),
            sha256: "BBBB2222CCCC".into(),
        };
        let ev = g.observe(
            new.clone(),
            LookupResult::NotFound {
                known: vec!["4.2.1.57".into()],
            },
        );
        assert!(matches!(
            ev,
            Some(GuardEvent::Paused {
                code: "version_unmatched",
                ..
            })
        ));
        assert!(g.pause().is_some());
        let change = g.to_json()["last_change"]
            .as_str()
            .unwrap_or("")
            .to_string();
        assert!(change.contains("Weixin.dll 已变化"), "{change}");
        // 同一异常指纹重复上报不应刷日志
        assert!(g
            .observe(
                new.clone(),
                LookupResult::NotFound {
                    known: vec!["4.2.1.57".into()]
                }
            )
            .is_none());

        // 用户适配并补上 profile（假设已真机验证）→ 再观测到同一 dll 不应恢复；
        // 说明遵循 needs_check：同一指纹不重评估，需要重启 engine。
        assert!(!g.needs_check(&new));

        // 微信升级到下一个版本且命中已验证 profile → 自动恢复
        let newer = DllSnapshot {
            pid: 300,
            sha256: "CCCC".into(),
            ..new
        };
        let ev = g.observe(newer, found("4.2.2.1", true, true));
        assert!(
            matches!(ev, Some(GuardEvent::Resumed { to: ref v, from: None }) if v == "4.2.2.1")
        );
        assert!(g.pause().is_none());
    }

    #[test]
    fn restart_same_dll_is_rechecked_but_not_flagged_as_change_of_bytes() {
        let mut g = DllGuard::new();
        let s1 = snap(100, "AAAA", 12);
        g.observe(s1, found("4.2.1.57", true, true));
        let mut s2 = snap(200, "AAAA", 12);
        s2.modified = Some(std::time::UNIX_EPOCH); // 同内容不同 pid/时间
        let ev = g.observe(s2, found("4.2.1.57", true, true));
        assert!(matches!(ev, Some(GuardEvent::Ready { .. })));
        let change = g.to_json()["last_change"]
            .as_str()
            .unwrap_or("")
            .to_string();
        assert!(change.contains("微信进程重启"), "{change}");
        assert!(!change.contains("Weixin.dll 已变化"), "{change}");
    }

    #[test]
    fn missing_dll_pauses_and_no_wechat_does_not_change_state() {
        let mut g = DllGuard::new();
        let s = snap(1, "AAAA", 1);
        g.observe(s, found("4.2.1.57", true, true));
        assert!(g.observe_no_wechat().is_none());
        assert!(g.pause().is_none(), "微信退出不应误报暂停");

        let ev = g.observe_missing("找不到 Weixin.dll".into());
        assert!(matches!(ev, Some(GuardEvent::Missing { .. })));
        assert_eq!(g.pause().unwrap().code, "weixin_dll_missing");
        assert!(g.to_json()["paused"].as_bool().unwrap());
        // 原因相同的重复缺失不刷事件
        assert!(g.observe_missing("找不到 Weixin.dll".into()).is_none());
    }

    #[test]
    fn status_shape_is_stable_when_never_evaluated() {
        let g = DllGuard::new();
        let j = g.to_json();
        for key in [
            "paused",
            "code",
            "reason",
            "guidance",
            "profile",
            "dll",
            "last_change",
        ] {
            assert!(j.get(key).is_some(), "缺字段 {key}: {j}");
        }
        assert_eq!(j["paused"], false);
        assert!(j["dll"].is_null());
    }
}
