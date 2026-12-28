# ADR 0003：把只读 SQL 校验和 WAL 压力闸门下沉为独立安全护栏

- 状态：已采用（2026-12-24）
- 相关：[ADR 0002](0002-media-message-boundary.md)、[顶层架构](../../ARCHITECTURE.md)、[只读事故记录](../incidents/2026-11-10-sql.md)

## 背景

`sqlguard`（只读 SQL 校验、敏感表拦截、LIMIT 补齐）和 `walwatch`（按 `-wal` 文件时间戳/大小与主库 mtime 判断写入压力）原本住在 `wxlink-core`。它们实际只用 `std` 做文本词法和文件元数据判断，不打开 SQLite、不调用微信 Service，也不依赖 Windows。

但 `wxlink-payload` 的查询前闸门和 `wxlink-cli doctor` 都必须使用它们，于是：

- 安全规则和 core 的在线错误类型、整个业务整合层绑在一起；
- 想单独验证“所有路径都会拦危险 SQL”时，要先编译依赖很多的 core；
- 错误类型 `WxError::Database` 是 core 业务类型，纯规则库反而不能独立复用。

这不是“文件小所以拆”，而是最接近真实数据库操作的安全闸门应由无在线依赖的底层拥有，宿主和注入 DLL 可以拿到同一份规则。

## 决定

1. 新增 **`wxlink-sqlite-guard`**，只依赖 Rust 标准库，公开 `sqlguard` 与 `walwatch` 两个模块。SQL 词法校验、敏感表、关键字、LIMIT 规则和压力阈值不改；原有的 SQL 注入/绕过 8 个测试与 WAL 压力/时间窗口 9 个测试随实现迁移，共 17 个。
2. `sqlguard` 不再引用 `WxError`，拒绝时返回自己的 `SqlGuardError(String)`（`Display` 就是原来的中文原因）。`ensure_limit` 保持返回 `String`。
3. `wxlink-core::sqlguard` 保留旧路径：`check` 调用护栏库并把错误映射回 **`WxError::Database`**，`ensure_limit` 转发；`wxlink-core::walwatch` 转发原公开项。旧调用方看到的错误码 `database_error`、中文原因、类型和返回语义保持兼容。另加 1 个兼容包装测试守住这个转换。
4. `wxlink-payload` 对压力闸门和 SQL 校验直接依赖 `wxlink-sqlite-guard`，不再经 core 调这两个纯规则；它仍依赖 core 的 `data`（读内存句柄/调微信 SQLite）、`ipc`、`profile`、`seh`、`send`，这些是真实在线能力，不假装能切断。
5. 架构门禁登记第 22 个 crate：护栏库允许内部依赖为空，core 和 payload 可依赖它；没有新增任何向 core 的反向边。

## 没选择的路线

- **塞进 `wxlink-common`**：common 是时间、默认值、诊断等跨入口通用工具；SQLite 敏感表和 WAL 阈值是领域安全策略，混在一起会让通用库承担业务规则。
- **保留在 core 只改文档**：依赖方向和维护边界没有变化，独立验证仍要拖上整套在线层。
- **顺手把 payload 的 data/seh/send 也拆出去**：那些确实与微信内存布局、异常处理或发送有关，拆面大、需要真机才能验证；本轮只迁移可用合成测试完整覆盖的纯规则。

## 验证与边界

- 新库 `cargo tree` 内部闭包只有自己；17 个迁移测试独立通过，core 兼容映射测试通过。
- 全量测试、严格 Clippy、架构门禁和发布构建结果见 [PROJECT-STATE](../../PROJECT-STATE.md) 当前快照。
- 不改 SQL 策略内容、压力阈值、IPC 请求格式、payload 执行流程或错误中文文案；没有注入真实微信。payload 只是换了规则的依赖来源，仍需将来在授权窗口做真机复验。
