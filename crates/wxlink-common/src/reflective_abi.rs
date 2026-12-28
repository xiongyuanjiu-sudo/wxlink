//! 反射注入器（`wxlink-inject`）与注入体（`wxlink-payload`）共享的 ABI 常量契约。
//!
//! 集中定义魔数、导出符号名与入口退出码，消除两端双写漂移。

/// 注入器写入配置导出 `[0]` 的魔数；普通 LoadLibrary 加载时为 0。
pub const REFLECTIVE_MAGIC: u64 = 0x5758_4C52_464C_0001;

/// 注入器通过 PE 导出表查找的配置变量符号名（`[magic, tls_index, copy_count, reserved]`）。
/// 两端共享本常量，普通注入与反射 DLL 均不把品牌字样暴露在导出名称表。
pub const CONFIG_EXPORT_NAME: &str = "AUX_RT_CONFIG";

/// 注入器通过 PE 导出表查找并经远程线程调用的入口函数符号名。
pub const BOOT_EXPORT_NAME: &str = "aux_rt_boot";

/// `aux_rt_boot` 返回值：成功（worker 已接管镜像生命周期）。
pub const BOOT_OK: u32 = 0;
/// 入口 `DllMain` 返回 false（可能已启动 worker，注入器保守不释放远端镜像）。
pub const BOOT_ERR_ENTRY_FALSE: u32 = 1;
/// `RtlAddFunctionTable` 注册 `.pdata` 失败（保证未启动 worker，可安全释放镜像）。
pub const BOOT_ERR_PDATA: u32 = 2;
/// PE 头解析无效（保证未启动 worker，可安全释放镜像）。
pub const BOOT_ERR_PE_HEADER: u32 = 3;
/// 控制页分配失败（保证未启动 worker，可安全释放镜像）。
pub const BOOT_ERR_CONTROL_ALLOC: u32 = 4;
/// 线程 TLS 初始化失败（保证未启动 worker，可安全释放镜像）。
pub const BOOT_ERR_TLS_INIT: u32 = 5;
