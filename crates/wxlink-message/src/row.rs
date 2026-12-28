/// 消息及其显示信息。生产者负责解析发言人，消费者无需持有数据库连接。
#[derive(Debug, Clone)]
pub struct MessageRow {
    pub db: String,
    pub local_id: String,
    pub sender_id: String,
    /// 分库 Name2Id 和全局 SenderName2Id 独立编号，不能跨库比较行号。
    pub sender_name: String,
    /// 由生产者按本机账号判定；不同分库中本机的 sender_id 可以不同。
    pub is_self: bool,
    pub local_type: i64,
    pub create_time: i64,
    pub body: String,
    pub group_sender: Option<String>,
    pub kind: String,
    pub text: String,
    pub error: Option<String>,
    /// 已解析昵称；为空时调用方可使用 `display_sender()`。
    pub sender_display: String,
    pub sender_wxid: String,
    pub quote_text: Option<String>,
}

impl MessageRow {
    pub fn display_sender(&self) -> String {
        // 系统提示的主语已经写在正文里，显示行号会误导读者。
        if crate::msgtype::decode(self.local_type).base == 10000 {
            return String::new();
        }
        if self.is_self {
            return "我".to_string();
        }
        // 部分分库的 sender_name 指向群本身，优先采用消息自带的群前缀。
        if let Some(g) = &self.group_sender {
            if !g.is_empty() {
                return g.clone();
            }
        }
        if !self.sender_name.is_empty() {
            return self.sender_name.clone();
        }
        format!("id={}", self.sender_id)
    }
}
