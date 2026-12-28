//! CLI 保留原来的模块路径；密钥缓存的唯一实现已移到 core，实时只读层也使用它。
pub(crate) use wxlink_core::keyring::*;
