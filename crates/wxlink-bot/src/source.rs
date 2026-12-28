use crate::BotConfig;
use wxlink_message::MessageRow;

/// 按事件表名解析会话，按时间正序返回最近 limit 条。历史可包含本轮消息。
pub trait MessageSource {
    fn resolve(&self, table: &str) -> Option<&str>;
    fn contact_count(&self) -> usize;
    fn read_messages(&self, target: &str, limit: usize) -> Result<Vec<MessageRow>, String>;
}

// 只有默认构造入口持有真实服务。外部读取器不具备发送或读取本机记忆的能力。
pub(crate) enum Source {
    Offline(Box<dyn MessageSource + Send + Sync>),
    #[cfg(feature = "host")]
    Wechat(Box<Wechat>),
}

impl Source {
    pub fn reader(&self) -> &dyn MessageSource {
        match self {
            Self::Offline(reader) => reader.as_ref(),
            #[cfg(feature = "host")]
            Self::Wechat(reader) => reader.as_ref(),
        }
    }

    pub fn offline(&self) -> bool {
        matches!(self, Self::Offline(_))
    }

    pub fn configure(&mut self, cfg: &mut BotConfig) {
        match self {
            Self::Offline(_) => {
                // 保留人设和上下文预算，首次构造和热重载都禁止创建模型客户端。
                if let Some(model) = &mut cfg.llm {
                    model.enabled = false;
                }
            }
            #[cfg(feature = "host")]
            Self::Wechat(host) => {
                // 只热更新白名单，绝不重建 Service：重建会脱离 engine 共享的只读后端 Arc，
                // 并让每次热重载都把已解密快照缓存清空冷启动。
                host.service.config.allow = cfg.allow.clone();
            }
        }
    }
}

#[cfg(feature = "host")]
pub(crate) struct Wechat {
    pub service: wxlink_core::service::Service,
    reverse: wxlink_core::discover::ReverseMap,
}

#[cfg(feature = "host")]
impl Wechat {
    pub(crate) fn service(cfg: &BotConfig) -> wxlink_core::service::Service {
        use wxlink_core::service::{Config, Service};
        Service::new(Config::default().with_allow(cfg.allow.clone()))
    }

    pub fn connect(cfg: &BotConfig) -> Result<Source, String> {
        Self::connect_with_service(cfg, Self::service(cfg))
    }

    /// 复用调用方传入的 `Service`（engine 侧传 `read_service()` 克隆，共享其 `Arc` 只读后端与快照缓存）。
    /// `config` 是按值复制的，只改本句柄上的 `allow` 不会影响 engine 自己的发送白名单。
    pub(crate) fn connect_with_service(
        cfg: &BotConfig,
        mut service: wxlink_core::service::Service,
    ) -> Result<Source, String> {
        service.config.allow = cfg.allow.clone();
        let reverse = wxlink_core::discover::ReverseMap::build(&service)
            .map_err(|e| format!("建会话反查表失败: {e}"))?;
        Ok(Source::Wechat(Box::new(Self { service, reverse })))
    }
}

#[cfg(feature = "host")]
impl MessageSource for Wechat {
    fn resolve(&self, table: &str) -> Option<&str> {
        self.reverse.resolve(table)
    }
    fn contact_count(&self) -> usize {
        self.reverse.contact_count()
    }
    fn read_messages(&self, target: &str, limit: usize) -> Result<Vec<MessageRow>, String> {
        self.service
            .read_messages(target, limit)
            .map_err(|e| e.to_string())
    }
}
