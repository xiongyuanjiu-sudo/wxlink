# 运行数据与测试边界 · 94f9e71

以下仅根据源码和文件名整理，未读取个人配置内容。构建入口 `build.bat`；本地门禁 `ci.ps1`；远端 `.github/workflows/ci.yml`。目录 `profiles/` 有四份版本资料；`shots/`、`work/` 分别有 8 和 4 个跟踪文件，整理前核对引用。

| 数据 | 当前定位代码 | 迁移时需要保持的行为 |
|---|---|---|
| bot-config.toml、备份、bot-state.json、bot-drafts.json | bot/config、mood、draft | 配置相邻；显式配置路径与默认路径需分别验证 |
| rate-limit.toml、profiles/ | core/service | 保留显式路径优先级及旧目录发现 |
| 临时目录中的 wxlink-bot-runtime.json、wxlink-ratelimit.json、wxlink-llm-quota.json | engine/engine、core/ratelimit、quota | 多进程共享；不能把测试状态带回用户环境 |
| wxlink-tables.json、wxlink-push-seen.json | core/watch、mcp/push | 区分可重建缓存与历史去重状态 |
| IPC 文件、句柄缓存、崩溃报告 | core/ipc、payload/ops、ipc/crash | 保留现有临时目录限制与清理规则 |
| 导出快照、媒体、加密归档 | core/export、archive、archive_crypto | 用户显式选择目录，排除在自动迁移之外 |

双模式方向：标准目录 `%LOCALAPPDATA%\wxlink` 与便携 `runtime/`。迁移前先验证路径优先级、冲突处理和回退，当前阶段不移动文件。

## 按风险排序的待办

1. **P0 测试**：engine 的 contract 10 项、e2e 4 项启动真实进程；`WXLINK_TEST_CONFIG` 只见测试写入，未见生产读取。`bot_start_records_watch_targets` 请求 live 并在启动失败时提前返回；两个护栏断言通过完整 status 查询进程。先隔离，再用离线测试恢复覆盖。缺少依赖时显式报告，避免提前返回计为通过。
2. **P0 运行文件**：测试进程共享系统临时目录，固定文件名可能与运行实例重合。对照上表隔离临时目录及限流配置，验证失败退出也能恢复环境。
3. **P0 构建**：两套门禁重复；`-Offline` 只影响 deny；“零警告”原来只看退出码。统一执行路径，固定工具链前验证本机安装方式。
4. **P1 仓库**：根目录 `SENDER.md` 与 AGENTS 引用不符；状态历史应归档。以[工程基线](baseline.md)为准评估模块调整。
