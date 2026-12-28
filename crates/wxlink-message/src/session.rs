use serde::{Deserialize, Serialize};

/// 一个"最近活跃"的会话。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveSession {
    /// 会话 id（wxid / `*@chatroom` / filehelper ...）
    pub username: String,
    /// 显示名（备注 > 昵称 > 微信号 > wxid）
    pub display: String,
    /// 是否群聊
    pub is_group: bool,
    /// 消息表名
    pub table: String,
    /// 最新一条消息的时间戳（0 表示表是空的）
    pub last_time: i64,
    /// 最新一条消息的 local_id
    pub last_id: i64,
    /// 这张表在哪些分片库里（可能多个）
    pub dbs: Vec<String>,
    /// 最近消息条数（该表总行数，用于粗略判断活跃度）
    pub total: i64,
}

impl ActiveSession {
    /// 距今多少秒没说话。
    pub fn idle_secs(&self, now: i64) -> i64 {
        if self.last_time <= 0 {
            return i64::MAX;
        }
        (now - self.last_time).max(0)
    }
}

/// 一次会话发现的结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Discovery {
    /// 按 last_time 倒序
    pub sessions: Vec<ActiveSession>,
    /// 总共扫描了多少张消息表
    pub tables_scanned: usize,
    /// 有多少张表能反查到会话（其余是残留表）
    pub resolved: usize,
    /// 查失败的库
    pub failed_dbs: Vec<String>,
    /// 当时没打开的库（查不到）
    pub closed_dbs: Vec<String>,
}

/// 会话 id -> 消息表名。
///
/// 消息表命名和消息载荷同属 message 层；core 只再导出旧路径，离线归档库不再
/// 为了算一个表名而依赖整个在线 core。
pub fn table_of(username: &str) -> String {
    format!("Msg_{:x}", md5::compute(username.as_bytes()))
}

/// 判断一个字符串是否像消息表名。
pub fn is_msg_table(name: &str) -> bool {
    name.starts_with("Msg_") && name.len() == 4 + 32
}

/// 从表名还原 md5（用于在联系人里反查）。
pub fn md5_of_table(table: &str) -> Option<&str> {
    if is_msg_table(table) {
        Some(&table[4..])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_mappings() {
        // 实测值，不能错
        assert_eq!(
            table_of("wxid_democontact"),
            "Msg_ff016b47bdcb5f68f781ee1711dae007"
        );
        assert_eq!(
            table_of("filehelper"),
            "Msg_9e20f478899dc29eb19741386f9343c8"
        );
        assert_eq!(
            table_of("wxid_democontact2"),
            "Msg_5779574f1aa232d7649ad0d871990a2b"
        );
    }

    #[test]
    fn roundtrip() {
        let t = table_of("wxid_abc");
        assert!(is_msg_table(&t));
        assert_eq!(md5_of_table(&t).unwrap().len(), 32);
    }
}
