# ADR-0001：离线文件处理独立编译

状态：已接受

## 背景

读取导出的 JSON 或 HTML 只需要文件和序列化库。原来的格式模块随 core 一起编译，测试这些格式也要准备 Windows 平台构建环境。

## 决定

保留 Cargo workspace。数据流以值为边界，读者不需要持有来源的服务或连接。宿主提供 `MessageRow`，已有 JSON、HTML 和已解码 SQLite 快照提供 `ExportRecord`，后者可通过 `MessageRow::from` 转成相同输入。组装上下文前，调用方按会话选好历史并按时间正序传入。快照回放只使用已有摘要和显示信息，不重建原始字节。

| 模块 | 职责与边界 |
|---|---|
| `wxlink-message` | 消息行、联系人、附件、转发记录。`parser` 功能提供类型内容解析、XML 和群昵称解码。只消费模型时不启用它。 |
| `wxlink-formats` | 快照模型、格式转换和增量合并。文件中的时间文本沿用导出值。 |
| `wxlink-archive` | SQLite 快照读写、跨来源检索、附件检查、重导出过滤与格式写入；`backup` 单独启用归档打包与解包。 |
| `wxlink-paths`、`wxlink-state` | 前者选择运行目录、确定文件位置和执行迁移；后者负责配额、限流与跨进程计数。 |
| `wxlink-common` | 时间、默认值、诊断报告及宿主崩溃报告。 |
| `wxlink-ai`、`wxlink-assistant` | 前者提供模型客户端；后者处理配置、规则、上下文、人设、心情与草稿。助手只在快照契约测试中依赖格式库。 |
| `wxlink-core`、`wxlink-bot` | 保留宿主适配与旧调用路径。原始旧库补写、实时来源和运行时动作仍由宿主负责。 |
| GUI、Engine、MCP、CLI | GUI 只依赖 IPC 和路径库；Engine 组合宿主与业务模块。完整 CLI 与 MCP 保留宿主诊断。离线 CLI 关闭 `host`，不编译 IPC、服务、模型客户端或助手。 |

## 原因与影响

`wxlink_engine::Monitor` 管理事件队列与来源生命周期。启动函数接收会话列表和进程内通道，返回共享存活标志和一次性停止操作。空列表表示停止。显式停止或重启时断开旧队列，丢弃尚未处理的旧事件；来源自然退出后，主循环仍可先取完队列再重启。默认适配器继续使用微信监视线程，最多等待 3 秒退出，超时记录警告。重试退避、版本探测和 IPC 广播由完整宿主处理。

关闭默认功能时可单独构建监控和缓存。启用 `events` 后，[事件来源契约](../../crates/wxlink-engine/tests/event_sources.rs) 用内存和 JSON 快照驱动生产共用的 `EventFlow::process`。入口先更新计数和缓存、输出消息，再检查护栏、执行决策、按需入队并输出决策。测试使用合成版本状态和临时草稿文件。

`wxlink-message` 定义 `WatchedMessage`，原 `wxlink_core::watch` 路径继续可用。Engine 和独立 Bot 共用 `BotRuntime`，它把事件、会话反查结果、历史和记忆读取函数交给 `wxlink_assistant::DecisionRuntime`。会话策略通过后才读取历史。正式处理和沙盒试算共用上下文与回复策略，暂停检查、草稿入队与发送由宿主负责。

离线使用 `replay_latest`，传入单会话按时间正序排列的消息行。它仅处理最后一条，拒绝启用模型的配置，不读取本机记忆。快照缺失的 @ 列表和引用者身份保持未知。详见[来源与决策契约](../../crates/wxlink-assistant/tests/offline_contracts.rs)。

需要验证宿主行为时，用 `BotRuntime::with_source` 提供 `MessageSource`，调用方把事件传给 `handle`。来源解析会话并提供按时间正序排列的最近消息。构造和重载时都关闭模型，禁用发送和本机记忆。历史读取失败时跳过该事件。`Drafted` 仅返回候选，由外层决定是否入队。`--no-default-features` 构建只提供库，排除 core、IPC 和守护进程。默认 `BotRuntime::new` 保留微信适配器和原有历史读取失败时使用空历史的行为。见[宿主契约](../../crates/wxlink-bot/tests/host_sources.rs)。

通过 [CI 依赖检查](../../scripts/architecture.ps1) 限定工作区直接依赖，包括开发、构建、可选和平台依赖。单独读取离线 CLI 的实际依赖树，避免工作区功能合并掩盖问题。新增模块和调整依赖方向必须同时更新检查表。独立构建方法见[开发文档](../engineering/development.md)。后续切断了 catalog/GUI 对 core 的反向依赖，见 [ADR 0002](0002-media-message-boundary.md)。

重导出以 `ExportBundleMeta` 和 `Vec<ExportRecord>` 为来源边界。文件适配器可直接切换 SQLite、JSON 和 HTML；core 兼容入口提供旧库读取和可选媒体处理。宿主已有规范化记录时，`export_records` 复用相同的筛选和写入逻辑。归档模块无需读取宿主账号配置。参见[来源契约测试](../../crates/wxlink-archive/tests/reexport.rs)。

归档检索只读。显式写入 SQLite 时，解码表的重建与数据写入使用同一个事务。离线重导出覆盖目标时单独建库，在写入成功后替换。离线可执行文件仍需单独做发行审核。
