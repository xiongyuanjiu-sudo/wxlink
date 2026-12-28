use serde::{Deserialize, Serialize};

/// 单条消息媒体处理结果。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaResolution {
    /// ok_copied / decrypted / extracted_silk / thumb_only / remote_only /
    /// not_downloaded / encrypted_v2_key_missing / encrypted_v2_key_mismatch / db_voice_offline / none
    pub status: String,
    /// 相对导出主文件的路径（正斜杠，便于 HTML/Markdown 引用）
    pub rel_path: String,
    pub mime: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_path: String,
}

/// 合并转发（`chat_record` / `recordinfo`）中的单条记录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecordItem {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub datatype: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub data_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub speaker: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub time: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub desc: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub md5: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fmt: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub size: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<RecordItem>,
}
