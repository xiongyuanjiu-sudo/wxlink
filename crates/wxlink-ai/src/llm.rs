//! OpenAI 兼容客户端与回复文本处理。
//!
//! # 这个端点的两个硬性要求（实测）
//!
//! 1. **必须流式**：非流式直接返回
//!    `{`"error":`{`"message":"Non-stream chat request is currently not supported"`}`}`
//! 2. **第一条消息必须是 system**：否则返回
//!    `first message is not system prompt`
//!
//! 这两条不是 OpenAI 标准，是这个代理的实现约束。代码里已经固定这么做，
//! 换端点也能工作（标准接口同样接受流式和 system 首条）。
//!
//! # 超时与失败
//!
//! 单次调用默认 30 秒超时。失败时**不抛给调用方去自杀** ——
//! bot 是常驻服务，一次 LLM 失败不该让整个进程退出。
//! 见 `bot` 侧的 fallback 处理。

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::http;
use wxlink_common::defaults;

/// LLM 配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmConfig {
    /// 端点地址，必须是 `http://host:port/v1` 形式（不带 `/chat/completions`）。
    pub base_url: String,

    /// API key。支持 ${ENV_VAR} 形式从环境变量读。
    ///
    /// # 为什么支持环境变量
    ///
    /// 把 key 明文写进配置文件后，一不小心就会跟着配置被提交/截图/发出去。
    /// 写成 "${DEEPSEEK_API_KEY}" 就从环境变量读，配置文件本身可以公开。
    #[serde(default)]
    pub api_key: String,

    /// 模型名。
    #[serde(default = "default_model")]
    pub model: String,

    /// 人设（作为 system 消息）。**必填** —— 这个端点要求首条是 system。
    pub system_prompt: String,

    /// 单次生成的最大 token 数。
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,

    /// 温度。越高越随机。
    #[serde(default = "default_temperature")]
    pub temperature: f32,

    /// 单次调用超时（秒）。
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn default_model() -> String {
    defaults::DEFAULT_LLM_MODEL.to_string()
}
fn default_max_tokens() -> u32 {
    defaults::DEFAULT_LLM_MAX_TOKENS
}
fn default_temperature() -> f32 {
    defaults::DEFAULT_LLM_TEMPERATURE
}
fn default_timeout() -> u64 {
    defaults::DEFAULT_LLM_TIMEOUT_SECS
}
pub use wxlink_common::defaults::MAX_CONTEXT_TOKENS;

impl LlmConfig {
    /// 解析出真正可用的 api key（支持 ${VAR} 形式）。
    pub fn resolve_api_key(&self) -> Result<String, String> {
        let raw = self.api_key.trim();
        if raw.is_empty() {
            return Err("llm.api_key 为空 —— 请填写 key 或写成 ${{环境变量名}}".into());
        }

        if let Some(var) = raw.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
            return std::env::var(var)
                .map_err(|_| format!("环境变量 {var} 未设置（llm.api_key 引用了它）"));
        }

        Ok(raw.to_string())
    }

    /// 校验配置是否可用。
    pub fn validate(&self) -> Result<(), String> {
        if !(self.base_url.starts_with("https://") || self.base_url.starts_with("http://")) {
            return Err(format!(
                "llm.base_url 必须是 https:// 或 http:// 开头。当前: {}",
                self.base_url
            ));
        }
        if crate::http::is_insecure_remote_http(&self.base_url) {
            tracing::warn!(
                base_url = %self.base_url,
                "llm.base_url 使用明文 http:// 连接远程服务，API Key 与对话内容未加密；建议切换为 https://"
            );
        }
        if self.system_prompt.trim().is_empty() {
            return Err("llm.system_prompt 不能为空（这个端点要求首条消息是 system）".into());
        }
        self.resolve_api_key()?;
        Ok(())
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }
}

/// OpenAI 兼容工具定义（`tools` 数组元素）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ToolFunctionDef,
}

impl ToolDefinition {
    pub fn function(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: serde_json::Value,
    ) -> Self {
        Self {
            kind: "function".to_string(),
            function: ToolFunctionDef {
                name: name.into(),
                description: description.into(),
                parameters,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFunctionDef {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// 模型返回或历史消息中携带的一次工具调用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "default_tool_type")]
    pub kind: String,
    pub function: ToolFunctionCall,
}

fn default_tool_type() -> String {
    "function".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFunctionCall {
    pub name: String,
    pub arguments: String,
}

/// 一条对话消息。
///
/// 多模态与工具调用说明：当 `images`、`tool_calls` 为空且 `tool_call_id`/`name` 为 `None` 时，
/// 序列化与旧版完全一致（`{"role":..,"content":"..."}`），保证纯文本请求的 JSON 与缓存/前缀命中行为零变化；
/// 当 `images` 非空时按 OpenAI 视觉标准输出数组；当包含 `tool_calls` 或 `role="tool"` 时按 OpenAI 函数调用标准输出。
#[derive(Debug, Clone, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub images: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Serialize for ChatMessage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeSeq, SerializeStruct};

        #[derive(Serialize)]
        struct TextPart<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            text: &'a str,
        }
        #[derive(Serialize)]
        struct ImageUrl<'a> {
            url: &'a str,
        }
        #[derive(Serialize)]
        struct ImagePart<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            image_url: ImageUrl<'a>,
        }
        struct VisionSeq<'a> {
            text: &'a str,
            images: &'a [String],
        }
        impl Serialize for VisionSeq<'_> {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut seq = s.serialize_seq(Some(1 + self.images.len()))?;
                seq.serialize_element(&TextPart {
                    kind: "text",
                    text: self.text,
                })?;
                for u in self.images {
                    seq.serialize_element(&ImagePart {
                        kind: "image_url",
                        image_url: ImageUrl { url: u.as_str() },
                    })?;
                }
                seq.end()
            }
        }

        let extra = usize::from(!self.tool_calls.is_empty())
            + usize::from(self.tool_call_id.is_some())
            + usize::from(self.name.is_some());
        let mut st = serializer.serialize_struct("ChatMessage", 2 + extra)?;
        st.serialize_field("role", &self.role)?;
        if !self.tool_calls.is_empty() && self.content.is_empty() && self.images.is_empty() {
            // OpenAI 协议允许 assistant 发起 tool_calls 时 content 为 null。
            st.serialize_field("content", &Option::<&str>::None)?;
        } else if self.images.is_empty() {
            st.serialize_field("content", &self.content)?;
        } else {
            st.serialize_field(
                "content",
                &VisionSeq {
                    text: &self.content,
                    images: &self.images,
                },
            )?;
        }
        if !self.tool_calls.is_empty() {
            st.serialize_field("tool_calls", &self.tool_calls)?;
        }
        if let Some(id) = &self.tool_call_id {
            st.serialize_field("tool_call_id", id)?;
        }
        if let Some(name) = &self.name {
            st.serialize_field("name", name)?;
        }
        st.end()
    }
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: content.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }
    }
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }
    }
    pub fn assistant_tool_calls(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
            images: Vec::new(),
            tool_calls,
            tool_call_id: None,
            name: None,
        }
    }
    pub fn tool_result(
        tool_call_id: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: "tool".into(),
            content: content.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            name: Some(name.into()),
        }
    }

    /// 给这条消息附带图片 data URL（多模态输入）。
    pub fn with_images(mut self, images: Vec<String>) -> Self {
        self.images = images;
        self
    }

    /// 去掉图片只留文本（端点不支持图片输入时降级纯文本用）。
    pub fn without_images(&self) -> Self {
        Self {
            role: self.role.clone(),
            content: self.content.clone(),
            images: Vec::new(),
            tool_calls: self.tool_calls.clone(),
            tool_call_id: self.tool_call_id.clone(),
            name: self.name.clone(),
        }
    }
}

/// 一次生成的结果。
#[derive(Debug, Clone)]
pub struct Reply {
    /// 生成的文本（已 trim）
    pub text: String,
    /// 耗时（毫秒）
    pub elapsed_ms: u64,
    /// 收到多少个流式分片（诊断用）
    pub chunks: usize,
}

/// LLM 客户端。
#[derive(Debug, Clone)]
pub struct Client {
    cfg: LlmConfig,
    key: String,
}

impl Client {
    pub fn new(cfg: LlmConfig) -> Result<Self, String> {
        cfg.validate()?;
        let key = cfg.resolve_api_key()?;
        Ok(Self { cfg, key })
    }

    /// 构造用于 [`crate::model::ChatModel`] 端口的客户端：system 由每次请求的 `messages` 自带，
    /// 复用 URL/密钥校验与连接参数，不再要求旧 `reply()` 接口的 `system_prompt` 字段。
    pub fn new_model_client(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
        timeout_secs: u64,
    ) -> Result<Self, String> {
        Self::new(LlmConfig {
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            system_prompt: "wxlink chat model port".to_string(),
            max_tokens: defaults::DEFAULT_LLM_MAX_TOKENS,
            temperature: defaults::DEFAULT_LLM_TEMPERATURE,
            timeout_secs: timeout_secs.max(1),
        })
    }

    pub fn config(&self) -> &LlmConfig {
        &self.cfg
    }

    /// `ChatModel` 新引擎使用的完整端点地址（不改动旧入口行为）。
    pub(crate) fn chat_endpoint(&self) -> String {
        self.cfg.endpoint()
    }

    /// 已解析的 API key（只用于请求头与错误脱敏，绝不拼进对外错误文本）。
    pub(crate) fn resolved_api_key(&self) -> &str {
        &self.key
    }

    /// 配置中的默认模型名（`CompletionRequest.model` 为空时兜底）。
    pub(crate) fn default_model_name(&self) -> &str {
        &self.cfg.model
    }

    /// 生成回复（**简化入口**，不做 token 预算）。
    ///
    /// history 是**之前**的对话（不含本轮），按时间正序。
    /// 本轮的 user 消息由 user_text 给出。
    ///
    /// # 什么时候该用 complete 而不是这个
    ///
    /// bot 的正式路径走 [Client::complete] —— 那边由 `wxlink_bot::context`
    /// 负责按 token 预算裁剪、压缩早期历史、标注发言人。
    /// 这个入口只保留给「一次性试一下」的场景（`--test-llm`、联调测试）。
    pub fn reply(&self, history: &[ChatMessage], user_text: &str) -> Result<Reply, String> {
        // ★ 组装消息：system 必须第一条（端点硬性要求）
        let mut messages: Vec<ChatMessage> = Vec::with_capacity(history.len() + 2);
        messages.push(ChatMessage::system(&self.cfg.system_prompt));

        // 历史**全带上**，不做条数截断。
        //
        // # 为什么不在这里截
        //
        // 「带多少」是长度问题，该由 token 预算决定，不是条数。
        // bot 的正式路径走 `complete`（由 context 模块组装），
        // 根本不经过这里；这个入口只有联调测试会用，历史通常为空。
        //
        // 唯一要修的是角色交替：历史若以 assistant 开头（比如只截了
        // 后半段），有些严格实现会报错 —— 丢掉开头的 assistant。
        let mut trimmed: Vec<&ChatMessage> = history.iter().collect();
        while trimmed
            .first()
            .map(|m| m.role == "assistant")
            .unwrap_or(false)
        {
            trimmed.remove(0);
        }
        for m in trimmed {
            messages.push(m.clone());
        }
        messages.push(ChatMessage::user(user_text));

        self.complete(messages)
    }

    /// 用**已经组装好的**消息列表调一次模型。
    ///
    /// # 谁负责组装
    ///
    /// 调用方。这样「带多少上下文、怎么压缩、发言人怎么标」全部留在
    /// 上层（`wxlink_bot::context`），core 只负责把消息发出去。
    /// 否则每加一条上下文策略都要改 core，而 core 不该知道微信怎么聊天。
    ///
    /// # 第一条必须是 system
    ///
    /// 这不是风格问题，是这个端点（以及不少 OpenAI 兼容代理）的硬性要求：
    /// 首条不是 system 会直接返回 `first message is not system prompt`。
    /// 这里主动检查，比让服务端报一句看不懂的话好。
    pub fn complete(&self, messages: Vec<ChatMessage>) -> Result<Reply, String> {
        self.complete_with_limit(messages, 500)
    }

    /// 与 [`Client::complete`] 相同，但允许调用方覆盖最大字符截断上限。
    pub fn complete_with_limit(
        &self,
        messages: Vec<ChatMessage>,
        max_reply_chars: usize,
    ) -> Result<Reply, String> {
        if messages.first().map(|m| m.role.as_str()) != Some("system") {
            return Err("消息列表第一条必须是 system（端点硬性要求）".into());
        }
        if messages.len() < 2 {
            return Err("消息列表至少要有 system + 一条对话".into());
        }
        self.send_with_limit(messages, max_reply_chars)
    }

    /// 真正发请求。`reply` / `complete` 共用这一段。
    fn send_with_limit(
        &self,
        messages: Vec<ChatMessage>,
        max_reply_chars: usize,
    ) -> Result<Reply, String> {
        let started = std::time::Instant::now();

        let body = serde_json::json!({
            "model": self.cfg.model,
            "messages": messages,
            "max_tokens": self.cfg.max_tokens,
            "temperature": self.cfg.temperature,
            // 这个端点只支持流式，必须带
            "stream": true,
        });
        let body_str = serde_json::to_string(&body).map_err(|e| format!("请求序列化失败: {e}"))?;

        let mut acc = String::new();
        let mut chunks = 0usize;
        let mut api_error: Option<String> = None;

        let result = http::post_stream(
            &self.cfg.endpoint(),
            Some(&self.key),
            &body_str,
            Duration::from_secs(self.cfg.timeout_secs),
            |line| {
                // 每行是一个 JSON。解析失败就跳过（可能是心跳/注释行）
                let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                    return Ok(true);
                };

                // 有些服务端把错误塞在流里
                if let Some(e) = v.get("error") {
                    let msg = e
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("未知错误");
                    api_error = Some(msg.to_string());
                    return Ok(false);
                }

                if let Some(c) = v
                    .get("choices")
                    .and_then(|c| c.get(0))
                    .and_then(|c| c.get("delta"))
                    .and_then(|d| d.get("content"))
                    .and_then(|t| t.as_str())
                {
                    acc.push_str(c);
                    chunks += 1;
                }
                Ok(true)
            },
        );

        if let Some(e) = api_error {
            return Err(format!("模型返回错误: {e}"));
        }

        match result {
            Ok(()) => {}
            Err(e) => {
                let mut msg = format!("调用 LLM 失败: {e}");
                if !e.body.is_empty() {
                    msg.push_str(&format!(
                        " | 响应: {}",
                        e.body.chars().take(300).collect::<String>()
                    ));
                }
                return Err(msg);
            }
        }

        let text = clean_reply_with_limit(&acc, max_reply_chars);
        if text.is_empty() {
            return Err("模型返回了空回复".into());
        }

        Ok(Reply {
            text,
            elapsed_ms: started.elapsed().as_millis() as u64,
            chunks,
        })
    }
}

/// 清理模型输出。
///
/// # 为什么需要
///
/// 模型经常会：
/// - 在开头加"回复："之类的标签
/// - 用引号包起来
/// - 生成很长一段（微信里一长串很难看）
///
/// 这里做最小处理：去掉首尾空白和包裹引号，超长按**字符**截断。
/// 清理模型输出（默认最多 500 字符）。
pub fn clean_reply(raw: &str) -> String {
    clean_reply_with_limit(raw, 500)
}

/// 清理模型输出并按字符上限截断。
pub fn clean_reply_with_limit(raw: &str, max_chars: usize) -> String {
    let mut s = raw.trim().to_string();

    // 去掉整体包裹的引号
    let pairs = [('"', '"'), ('“', '”'), ('「', '」'), ('\'', '\'')];
    for (open, close) in pairs {
        let n = s.chars().count();
        if n > 2 && s.starts_with(open) && s.ends_with(close) {
            let inner: String = s.chars().skip(1).take(n - 2).collect();
            s = inner.trim().to_string();
        }
    }

    // 去掉"回复："这类前缀
    // ★ 这里要列全**当前人设**可能冒出来的自称前缀。
    //
    // 模型有时会把「发言人标签」当成回复格式的一部分，生成成
    // 「阿宁：在的」。不剥掉就原样发到微信里。
    //
    // 换人设时记得同步这个列表 —— 它和 persona.rs 是配套的。
    // ★ 「我：」必须在这里，而且要**循环剥**。
    //
    // # 为什么会冒出来（实测）
    //
    // 群聊里 user 侧每条消息都带「发言人：」前缀，assistant 侧不带。
    // 模型学到的规律是「这个群里每句话都有名字前缀」，于是给自己的
    // 回复也加，名字用的是 sender 字段里的「我」。
    //
    // 更麻烦的是**累积**：上一轮带前缀的回复进入历史，模型照着学，
    // 变成 `我：我：我：既然打不开…`。所以单次 strip 不够，要循环。
    //
    // 实测：私聊 0 条带前缀，群聊 9 条里 8 条带。
    loop {
        let before = s.len();
        for prefix in [
            // 模型把自己当成了发言人
            "我：",
            "我:",
            "我 :",
            "回复：",
            "回复:",
            "答：",
            "答:",
            // 当前默认人设（阿宁）
            "阿宁：",
            "阿宁:",
            "阿宁 :",
            // 历史旧人设名前缀（兼容自定义仍沿用旧名的 prompt）
            "大肥鱼：",
            "大肥鱼:",
            "大肥鱼 :",
            "本鱼：",
            "本鱼:",
            // 旧人设 / 角色名残余，保留兼容
            "小鲸鱼：",
            "小鲸鱼:",
            "assistant：",
            "assistant:",
            "Assistant：",
            "Assistant:",
        ] {
            if let Some(rest) = s.strip_prefix(prefix) {
                s = rest.trim().to_string();
            }
        }
        if s.len() == before {
            break;
        }
    }

    // ★ 把 `||` 双气泡分隔符去掉。
    //
    // # 为什么必须处理
    //
    // 人设里教了模型「偶发双气泡用 `||` 分隔」（那是原版 LangBot 插件
    // 的能力 —— 它会把这个符号拆成两条独立消息发出去）。
    //
    // **wxlink 没有这个能力**：一条 `send` 就是一条消息。不处理的话
    // `？||谢啥啊 突然这么客气` 会原样显示在微信里，那个 `||` 很难看。
    //
    // 换成空格而不是删掉：`？||谢啥啊` -> `？ 谢啥啊`，
    // 读起来仍然自然（中文聊天本来就常用空格断句）。
    //
    // 顺带处理模型可能用的全角版本 `｜｜`。
    for sep in ["||", "｜｜"] {
        while s.contains(sep) {
            s = s.replacen(sep, " ", 1);
        }
    }
    // 合并连续空白（替换后可能产生多个空格）
    s = collapse_ascii_runs(s, b' ');
    s = s.trim().to_string();

    // ★ 剥掉乱码字符（U+FFFD 替换字符）。
    //
    // # 为什么必须有这道兜底（2026-11-11 用户看到 bot 发乱码）
    //
    // 乱码有两个来源，都出现在**输入**侧：
    //
    // 1. 微信把长文本用 zstd 压缩存储，我们没解压就读（已修，见
    //    `parse_message` 和 `service.rs`）
    // 2. 历史里已经损坏的旧消息 —— 那些 U+FFFD 是**信息已经丢失**的
    //    痕迹，修不回来，只能不带上
    //
    // 但模型看到上下文里的 `(�/� ` 之后，会**模仿这个形态**输出，
    // 于是回复里也出现替换字符。这道兜底把输出里的替换字符剥掉。
    //
    // # 为什么是剥掉而不是替换成别的
    //
    // 替换字符周围通常是二进制噪音，留着任何一个都难看。
    // 但如果整条只剩替换字符，剥完就是空串 —— 那种情况返回空，
    // 让上层走兜底回复，比发一串问号好。
    if s.contains('\u{FFFD}') {
        // 按行处理，两种策略：
        //   - 乱码字符占比高（>25%）的整行丢掉 —— 剩下的只会是残渣
        //   - 占比低的把乱码字符剥掉，保留正常内容
        //
        // # 为什么不能只「剥字符」
        //
        // 实测一条消息解压出来是 `(\u{FFFD}/\u{FFFD} xm\u{3} k.i 这几句是约人…`。
        // 只剥 U+FFFD 会留下 `(/ xm k.i 这几句是约人…` ——
        // 开头那截 `(/ xm ` 是二进制残渣，比整行丢掉更难看。
        //
        // # 为什么阈值是 25%
        //
        // 正常中文里几乎不会出现 U+FFFD。一段文本里超过四分之一的字符
        // 是替换字符，说明这一行的字节结构已经废了，剥不干净。
        let mut kept: Vec<String> = Vec::new();
        for line in s.lines() {
            let total = line.chars().count();
            if total == 0 {
                continue;
            }
            let bad = line.chars().filter(|c| *c == '\u{FFFD}').count();
            // 乱码为主 -> 整行丢
            if bad * 4 > total {
                continue;
            }
            // 行首是**二进制残渣**时才整行丢。
            //
            // 实测：`(\u{FFFD}/\u{FFFD} xm\u{3}\u{FFFD} k.i 这几句是约人…`
            // 乱码只占 12%（3/24），但开头那截 `(/ xm ` 剥不干净。
            //
            // # 判据为什么是「前 2 个字符里有乱码」
            //
            // 不能放宽到前 6 个：正常句子也可能中间夹一个乱码
            // （实测 `你好\u{FFFD}呀 今天聊聊什么…`），那种要保留内容。
            // 而二进制残渣一定**从第 0 或第 1 个字符**就开始乱，
            // 因为 zstd 魔数就在最前面。
            let mut head = line.chars().take(2);
            let head_is_garbage =
                head.any(|c| c == '\u{FFFD}' || (c.is_control() && c != '\n' && c != '\t'));
            if head_is_garbage {
                continue;
            }
            let cleaned: String = line.chars().filter(|c| *c != '\u{FFFD}').collect();
            let cleaned = cleaned.trim();
            // 剥完只剩标点/空白的也算没意义
            if cleaned.chars().any(|c| c.is_alphanumeric()) {
                kept.push(cleaned.to_string());
            }
        }
        s = kept.join("\n");
    }

    // ★ 剥离模型模仿上下文产生的「媒体/系统占位符」文本，避免直接发 `[图片 390.8KB]` 到微信。
    // 注意：保留微信自带文字表情（如 `[微笑]`、`[捂脸]`），只清除合成占位符格式。
    s = strip_media_placeholders(&s);

    // 微信里控制字符会显示成怪东西（模型偶尔会吐出 \u0000 \u0001 这类）
    s = s
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect::<String>();
    s = collapse_ascii_runs(s, b'\n');
    s = collapse_ascii_runs(s, b' ');
    s = s.trim().to_string();

    if !s.chars().any(|c| c.is_alphanumeric()) {
        return String::new();
    }

    // 微信单条消息别太长。按**字符**截断，不是字节。
    let max_chars = if max_chars == 0 {
        500
    } else {
        max_chars.clamp(50, 2000)
    };
    if s.chars().count() > max_chars {
        s = s.chars().take(max_chars).collect::<String>();
        s.push('…');
    }

    s
}

/// 把连续重复的 ASCII 字节（`' '` 或 `'\n'`）单趟折叠成单个。
///
/// 等价于旧 `while s.contains("\n\n") { s = s.replace("\n\n", "\n"); }`，但只分配最多一次新 String，
/// 不做多轮全文替换扫描。ASCII 字节不会出现在 UTF-8 多字节序列内部，按下标切片永远落在字符边界。
fn collapse_ascii_runs(s: String, needle: u8) -> String {
    let bytes = s.as_bytes();
    // 快速检查有没有连续两个 needle：没有则不重新分配
    if !bytes.windows(2).any(|w| w[0] == needle && w[1] == needle) {
        return s;
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut prev_is_needle = false;
    for &b in bytes {
        if b == needle {
            if !prev_is_needle {
                out.push(b);
            }
            prev_is_needle = true;
        } else {
            out.push(b);
            prev_is_needle = false;
        }
    }
    // out 来自合法 UTF-8 s 的子序列且只删 ASCII 字节，必为合法 UTF-8
    String::from_utf8(out).unwrap_or(s)
}

const SYNTHETIC_MEDIA_TAGS: &[&str] = &[
    "图片",
    "动画表情",
    "语音",
    "视频",
    "名片",
    "位置",
    "文件",
    "微信红包",
    "红包",
    "转账",
    "拍一拍",
    "通话",
    "聊天记录",
    "小程序",
    "应用消息",
    "视频号",
    "链接",
    "引用",
    "邮件",
    "音乐",
];

/// 剥离模型输出中误学来的 `[图片 390.8KB]` / `[动画表情 ...]` 等合成占位符。
fn strip_media_placeholders(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(open_idx) = rest.find('[') {
        out.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx + 1..];

        if let Some(close_rel) = after_open.find(']') {
            let inner = &after_open[..close_rel];
            let is_synthetic = !inner.contains('\n')
                && inner.chars().count() <= 80
                && SYNTHETIC_MEDIA_TAGS.iter().any(|tag| {
                    inner == *tag
                        || inner
                            .strip_prefix(tag)
                            .is_some_and(|tail| tail.starts_with(' '))
                });
            if is_synthetic {
                rest = &after_open[close_rel + 1..];
                continue;
            }
        }

        out.push('[');
        rest = after_open;
    }

    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> LlmConfig {
        LlmConfig {
            base_url: "http://127.0.0.1:3000/v1".into(),
            api_key: "test-key".into(),
            model: "m".into(),
            system_prompt: "你是阿宁".into(),
            max_tokens: 100,
            temperature: 0.8,
            timeout_secs: 30,
        }
    }

    #[test]
    fn validates_http_and_https_urls() {
        let mut c = cfg();
        c.base_url = "https://api.example.com/v1".into();
        assert!(c.validate().is_ok(), "应支持 https: {:?}", c.validate());

        c.base_url = "ftp://api.example.com/v1".into();
        let e = c.validate().unwrap_err();
        assert!(e.contains("https://"), "{e}");
    }

    #[test]
    fn rejects_empty_system_prompt() {
        let mut c = cfg();
        c.system_prompt = "   ".into();
        assert!(c.validate().is_err());
    }

    #[test]
    fn resolves_plain_key() {
        let c = cfg();
        assert_eq!(c.resolve_api_key().unwrap(), "test-key");
    }

    #[test]
    fn resolves_env_key() {
        std::env::set_var("WXLINK_TEST_LLM_KEY", "from-env");
        let mut c = cfg();
        c.api_key = "${WXLINK_TEST_LLM_KEY}".into();
        assert_eq!(c.resolve_api_key().unwrap(), "from-env");
        std::env::remove_var("WXLINK_TEST_LLM_KEY");
    }

    #[test]
    fn missing_env_key_reports_variable_name() {
        let mut c = cfg();
        c.api_key = "${WXLINK_DEFINITELY_NOT_SET}".into();
        let e = c.resolve_api_key().unwrap_err();
        assert!(e.contains("WXLINK_DEFINITELY_NOT_SET"), "{e}");
    }

    #[test]
    fn endpoint_joins_correctly() {
        let mut c = cfg();
        c.base_url = "http://h:3000/v1/".into();
        assert_eq!(c.endpoint(), "http://h:3000/v1/chat/completions");
    }

    #[test]
    fn cleans_wrapped_quotes() {
        assert_eq!(clean_reply("\"你好呀\""), "你好呀");
        assert_eq!(clean_reply("「你好」"), "你好");
    }

    /// 双气泡分隔符必须去掉。
    ///
    /// # 回归背景
    ///
    /// 人设里教了模型用 `||` 拆两条气泡。但 wxlink 一条 send 就是
    /// 一条消息，不处理的话 `？||谢啥啊 突然这么客气` 会原样发出去。
    #[test]
    fn strips_double_bubble_separator() {
        assert_eq!(clean_reply("？||谢啥啊"), "？ 谢啥啊");
        assert_eq!(clean_reply("笑死||那你真去了吗"), "笑死 那你真去了吗");
        // 全角也处理
        assert_eq!(clean_reply("行｜｜那就这样"), "行 那就这样");
        // 多个连用不留多余空格
        assert_eq!(clean_reply("a||b||c"), "a b c");
    }

    #[test]
    fn cleans_current_persona_prefix() {
        assert_eq!(clean_reply("阿宁：在的"), "在的");
        assert_eq!(clean_reply("大肥鱼：在的"), "在的");
        assert_eq!(clean_reply("本鱼：谁说的"), "谁说的");
        // 旧人设前缀保留兼容（用户可能自己写了旧人设）
        assert_eq!(clean_reply("小鲸鱼：在的"), "在的");
    }

    #[test]
    fn cleans_reply_prefix() {
        assert_eq!(clean_reply("回复：你好"), "你好");
    }

    /// 「我：」前缀必须剥掉，而且要能剥**累积**的。
    ///
    /// # 回归背景（用户报「你的发送内容全都带个 我:」）
    ///
    /// 群聊里 user 侧每条消息都带「发言人：」前缀，assistant 侧不带。
    /// 模型学到的规律是「这个群里每句话都有名字前缀」，于是给自己的
    /// 回复也加，名字用的是 sender 字段里的「我」。
    ///
    /// 前缀会**累积**：上一轮带前缀的回复进入历史，模型照着学，
    /// 变成 `我：我：我：既然打不开…`。实测群里 9 条自己发的有 8 条带。
    #[test]
    fn strips_self_prefix() {
        assert_eq!(clean_reply("我：行，那我闭嘴。"), "行，那我闭嘴。");
        assert_eq!(clean_reply("我:你好"), "你好");
        assert_eq!(clean_reply("我：我：在的"), "在的");
        assert_eq!(clean_reply("我：我：我：既然打不开"), "既然打不开");
        // 句子中间有「我：」不能误伤
        assert_eq!(clean_reply("他说我：你别走"), "他说我：你别走");
    }

    #[test]
    fn truncates_by_chars_not_bytes() {
        let long: String = "鲸".repeat(600);
        let out = clean_reply(&long);
        assert_eq!(out.chars().count(), 501, "应按字符截断，不是字节");
    }

    #[test]
    fn keeps_short_reply_intact() {
        assert_eq!(clean_reply("  你好  "), "你好");
    }

    /// ★ 输出里的乱码字符必须剥掉。
    ///
    /// # 回归背景（2026-11-11 用户看到 bot 发乱码）
    ///
    /// 乱码来自输入侧（微信把长文本 zstd 压缩存储，我们没解压），
    /// 但模型会**模仿上下文里的形态**，于是回复里也出现 `(�/� `。
    /// 输入侧的根因已经修了（parse.rs），这道是输出侧兜底。
    #[test]
    fn strips_replacement_characters_from_reply() {
        // 行中间夹一个乱码：剥掉，内容保留
        let garbled = "你好\u{FFFD}呀 今天怎么样 咱们聊聊";
        let out = clean_reply(garbled);
        assert!(!out.contains('\u{FFFD}'), "不能有替换字符: {out:?}");
        assert!(
            out.contains("你好") && out.contains("今天怎么样"),
            "正常内容要留下: {out:?}"
        );
    }

    /// 行首就是二进制残渣时，整条丢掉。
    ///
    /// `(\u{FFFD}/\u{FFFD} ` 是 zstd 魔数 `28 B5 2F FD` 被 UTF-8 lossy
    /// 解码的结果 —— 一整行都是压缩流残渣，剥不干净。
    #[test]
    fn drops_line_that_starts_with_binary_garbage() {
        let raw = "(\u{FFFD}/\u{FFFD} 你好呀 今天怎么样 咱们聊聊";
        let out = clean_reply(raw);
        assert!(!out.contains('\u{FFFD}'), "不能有替换字符: {out:?}");
        assert!(out.is_empty(), "整行是二进制残渣，要全丢: {out:?}");
    }

    /// 整行都是乱码时，那一行要整行丢掉。
    ///
    /// 只删字符会留下 `(/ ` 这种残渣，比整行丢掉更难看。
    #[test]
    fn drops_lines_that_are_only_garbage() {
        let raw = "(\u{FFFD}/\u{FFFD} \u{FFFD}\u{3}\u{FFFD}\n正常的一句话";
        let out = clean_reply(raw);
        assert!(!out.contains('\u{FFFD}'), "不能有替换字符: {out:?}");
        assert_eq!(out, "正常的一句话", "乱码行要整行丢掉: {out:?}");
    }

    /// ★ 乱码为主的整行要丢掉，不能只剥字符。
    ///
    /// # 回归背景
    ///
    /// 实测一条真实消息解压出来是：
    /// `(\u{FFFD}/\u{FFFD} xm\u{3} k.i 这几句是约人打游戏吧…`
    ///
    /// 只剥 U+FFFD 会留下 `(/ xm k.i 这几句是…` ——
    /// 开头那截 `(/ xm ` 是二进制残渣，比整条丢掉更难看。
    #[test]
    fn garbage_heavy_line_is_dropped_not_just_filtered() {
        let raw = "(\u{FFFD}/\u{FFFD} xm\u{3}\u{FFFD} k.i 这几句是约人打游戏吧\n正常内容在这儿";
        let out = clean_reply(raw);
        assert_eq!(out, "正常内容在这儿", "乱码为主的整行要丢掉: {out:?}");
    }

    /// 乱码占比低的行只剥字符，内容要保住。
    #[test]
    fn lightly_garbled_line_keeps_its_content() {
        let raw = "你好\u{FFFD}呀 今天聊聊什么 我想听你说说看 好久没见了 最近怎么样";
        let out = clean_reply(raw);
        assert!(!out.contains('\u{FFFD}'), "不能有替换字符: {out:?}");
        assert!(
            out.contains("你好") && out.contains("今天聊聊什么"),
            "正常内容要留下: {out:?}"
        );
    }

    /// 控制字符也不能出现在发送内容里（微信里会显示成怪东西）。
    #[test]
    fn strips_control_characters() {
        let raw = "你好\u{1}\u{2}呀";
        let out = clean_reply(raw);
        assert_eq!(out, "你好呀", "控制字符要剥掉: {out:?}");
    }

    /// 剥离模型模仿的媒体占位符，但保留真实文字与微信内置文字表情。
    #[test]
    fn strips_hallucinated_media_placeholders_but_keeps_emojis() {
        assert_eq!(clean_reply("[图片 390.8KB]"), "");
        assert_eq!(clean_reply("[动画表情 639.1KB] 哈哈哈"), "哈哈哈");
        assert_eq!(
            clean_reply("给你看这个 [图片 12KB] [微笑]"),
            "给你看这个 [微笑]"
        );
        assert_eq!(clean_reply("哈哈 [捂脸] 真行"), "哈哈 [捂脸] 真行");
        assert_eq!(clean_reply("[语音 5\"]"), "");
    }

    #[test]
    fn clean_reply_with_limit_respects_custom_cap() {
        let long = "一二三四五六七八九十".repeat(8); // 80 chars
        let capped = clean_reply_with_limit(&long, 60);
        assert_eq!(capped.chars().count(), 61);
        assert!(capped.ends_with('…'));
        assert_eq!(clean_reply_with_limit("大肥鱼 : 你好呀", 80), "你好呀");
    }
}

#[cfg(test)]
mod live_test {
    use crate::llm::{Client, LlmConfig};

    /// 真实端点联调测试 —— 需要 WXLINK_LLM_LIVE=1 才跑，避免 CI 无网络时失败。
    #[test]
    #[ignore = "需要单独授权访问真实模型端点"]
    fn live_call_works() {
        if std::env::var("WXLINK_LLM_LIVE").ok().as_deref() != Some("1") {
            eprintln!("跳过（设置 WXLINK_LLM_LIVE=1 启用）");
            return;
        }
        let api_key = std::env::var("WXLINK_LLM_KEY")
            .unwrap_or_else(|_| panic!("WXLINK_LLM_KEY 未设置，跳过或设置后重试"));
        let cfg = LlmConfig {
            base_url: "https://llm.example.invalid/v1".into(),
            api_key,
            model: "deepseek-v4.1-flash".into(),
            system_prompt: "你是阿宁，微信里的 AI 伙伴。说话简短（1-2句），别用客服腔。".into(),
            max_tokens: 100,
            temperature: 0.8,
            timeout_secs: 30,
        };
        let c = Client::new(cfg).expect("建客户端");
        let r = c.reply(&[], "你好呀").expect("调用失败");
        eprintln!("耗时 {} ms, {} 分片", r.elapsed_ms, r.chunks);
        eprintln!("回复: {}", r.text);
        assert!(!r.text.is_empty());
    }

    #[test]
    fn chat_message_serde_legacy_string_vs_vision_parts() {
        let plain = super::ChatMessage::user("你好");
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            r#"{"role":"user","content":"你好"}"#,
            "无图消息序列化必须与旧格式逐字节一致"
        );
        let vision = super::ChatMessage::user("看这只猫").with_images(vec![
            "data:image/jpeg;base64,AAAA".to_string(),
            "data:image/webp;base64,BBBB".to_string(),
        ]);
        let v: serde_json::Value = serde_json::to_value(&vision).unwrap();
        assert_eq!(v["role"], "user");
        let arr = v["content"]
            .as_array()
            .expect("带图消息 content 必须是数组");
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["type"], "text");
        assert_eq!(arr[0]["text"], "看这只猫");
        assert_eq!(arr[1]["type"], "image_url");
        assert_eq!(arr[1]["image_url"]["url"], "data:image/jpeg;base64,AAAA");
        assert_eq!(arr[2]["image_url"]["url"], "data:image/webp;base64,BBBB");
        assert!(vision.without_images().images.is_empty());
    }
}

#[cfg(test)]
mod collapse_prop_tests {
    use super::collapse_ascii_runs;

    fn old_collapse(mut s: String, needle: &str) -> String {
        while s.contains(needle) {
            s = s.replacen(needle, &needle[..1], 1);
        }
        s
    }

    #[test]
    fn collapse_ascii_runs_matches_repeated_replace_exactly() {
        let alphabet = [
            " ", "  ", "   ", "\n", "\n\n", "a", "中", "🐋", "\t", " | ", "x  ", "  \n  ",
        ];
        let mut seed = 0x1234_5678_9abc_def0u64;
        for _ in 0..20_000 {
            let mut s = String::new();
            let len = (seed % 30) as usize;
            for _ in 0..len {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let idx = ((seed >> 32) as usize) % alphabet.len();
                s.push_str(alphabet[idx]);
            }
            for n in ["  ", "\n\n"] {
                let ch = n.as_bytes()[0];
                let expect = old_collapse(s.clone(), n);
                let got = collapse_ascii_runs(s.clone(), ch);
                assert_eq!(got, expect, "输入: {s:?}");
            }
        }
    }
}
