# 运行文件分类与迁移边界

> 更新：2026-12-25（审计整改后）。运行根目录由[启动参数](development.md#首次初始化与目录选择m21起)选择；M21 起默认即为 Runtime 运行根（标准 `%LOCALAPPDATA%\WxLink` 或便携 `runtime/`），旧 Legacy 模式只在显式 `--legacy-paths` 时启用。`migrate --apply` 仍只复制第一行所列用户配置/状态文件，不复制缓存或自动发送开关。

程序默认安装目录为独立的 `%LOCALAPPDATA%\Programs\WxLink`（安装清单 `.wxlink-install.json` 只管理程序文件），默认数据根 `%LOCALAPPDATA%\WxLink` 与安装目录分离；`wxlink paths` 预览与实际启动由同一纯 `PathPlan` 解析（预览不建目录、不写文件），`wxlink init` 或应用首次启动幂等创建安全配置。`init_runtime_root` 创建的根目录与 `config/`、`data/`、`cache/` 子目录以及配置文件均收紧为当前用户与 `SYSTEM` 独占的受保护私有 DACL（SDDL `D:P(A;OICI;FA;;;<用户SID>)(A;OICI;FA;;;SY)`），后续在其中新建的文件与子目录通过 `OICI` 自动继承私有 ACL；重解析点一律拒绝。

| 用途 | 文件或目录 | 生命周期和迁移规则 |
|---|---|---|
| 用户配置与业务状态 | `config/` 下的 `bot-config.toml`、数字后缀的 `bot-config.toml.bak-*`、`rate-limit.toml`；`data/` 下的 `bot-drafts.json`、`bot-state.json` | Runtime 运行根下从指定旧目录复制，保留原件；新旧副本不会同步。显式 `--config <文件>` 时配置与该文件的相邻状态在文件所在目录。 |
| 自动发送开关 | `wxlink-bot-runtime.json` | Legacy 在 `%TEMP%`，Runtime 在 `data/`。单独保存，禁止从旧目录继承。 |
| 表清单缓存 | `wxlink-tables.json` | Legacy 在 `%TEMP%`，Runtime 在 `cache/`（`cache/` 由初始化创建，文件首次写入时生成）。按需重建，不迁移。 |
| 共享计数主本与镜像 | 持久主本 `%LOCALAPPDATA%\WxLink\shared-state\wxlink-llm-quota.json` 与 `wxlink-ratelimit.json`；`%TEMP%` 下同名文件为兼容镜像 | 跨标准/便携/显式 `--data-dir` 运行根共享，**不按运行根拆分**，也不因 Windows 存储感知或清理工具清空 `%TEMP%` 而清零账单/限流。`WXLINK_SHARED_STATE_DIR` 仅供测试隔离覆盖目录。默认双文件模式在文件锁内先更新 `%TEMP%` 镜像再原子写持久主本；若旧版进程只改了 `%TEMP%` 文件，下次新版更新会把两份状态按规则合并，绝不简单用时间戳互相覆盖。 |
| 计数锁文件与临时文件 | `<计数文件名去掉 .json>.lock`（真实如 `wxlink-llm-quota.lock`、`wxlink-ratelimit.lock`）、同目录 `*.tmp` | 锁文件长期存在，**豁免 `%TEMP%` 清理 TTL 白名单**（`wxlink-quota`/`ratelimit` 的 `.json` 本身也在 `cleanup_old` 豁免名单内，`.lock` 同样豁免）。默认双文件更新固定**先锁 `%TEMP%` 旧锁、再锁持久目录新锁**，杜绝反向加锁死锁。`.tmp` 文件仅用于原子替换，按 TTL 正常清理；文件无变化时不写盘。 |
| MCP 推送去重 | `<运行根>/data/wxlink-push-seen.json`（`%TEMP%` 旧文件只作一次性只读种子导入与回退） | v2 按命名空间记录已处理 key，原子替换写入；删除可能导致重启后重复推送。不放在 `%TEMP%` 主路径，避免清理后重推。 |
| 会话斜杠指令覆盖 | `<运行根>/data/session-overrides.json` | 持久化 `/new`（`context_since_unix`）、`/persona`（`persona_choice`）与 `/model`（`model_override`），私有 ACL + 原子替换；重启后恢复，配置热更新删掉人设预设或可选模型时自动清理悬空选择。只记录游标/预设名/模型名，不含聊天正文。 |
| 发送审计日志 | `<运行根>/data/send-audit.jsonl`（滚动备份 `send-audit.jsonl.1`） | engine 真发/预演、MCP 外部 UIA 写入门控等统一记录 JSONL：时间、`source`、`route`、`target`、解析出的 `wxid`、`text_len`、`text_sha256`、dry_run/ok/sent 与结果 `code`；**不记录消息正文**。父目录私有 DACL、旁路 `.lock` 跨进程文件锁 + 进程内互斥，默认超 8 MiB 滚动一次。 |
| 只读明文快照目录 | `%TEMP%\wxlink-read-<pid>-<时间戳>-<序号>\` | `LiveReadBackend` 复制/解密源库到此，目录在创建时即设私有 DACL（仅当前用户与 `SYSTEM` 完全控制，关闭继承）。`Service`/`LiveReadBackend` Drop 与 engine 优雅停机主动清理未借用快照；清理旧版 `cleanup_old` **跳过所有目录**，残留目录由 60 秒节流的死 PID 清扫回收：只删严格匹配命名、年龄 ≥60 秒、非重解析点且属主 PID 已终止的目录（删除期间持有已打开进程句柄防 PID 复用；`ERROR_INVALID_PARAMETER` 无进程时由 60s 年龄门槛兜底）。**绝不要手动删正在运行进程的 `wxlink-read-*` 目录**。 |
| 安装升级防自动拉起暂停标记 | `%TEMP%\wxlink-engine-launch-pause.json` | 安装器请求旧 engine 优雅停机前写入（含 `pipe`/`token`/`expires_unix`，默认 180 秒 TTL）。`ensure_engine_with` 检测到同管道未过期标记时不重复拉起 engine；过期/损坏自动失效（fail-open），Drop 只删自己 token 的文件。`cleanup_old` 对该前缀豁免。 |
| 进程间通信与控制 | `%TEMP%` 下的 `wxlink-ipc/`、`wxlink-handles.json`、控制标记和临时组件 | 保留现有进程约定，排除在迁移与通用缓存清理之外。常驻标志 `wxlink-resident.on` 与宿主看门狗 `wxlink-resident-owner.json` 只在各自 owner 存活/持有期间有效，进程异常退出由 payload 泵句柄看门狗自卸兜底。反射加载实例的存活标记 `wxlink-resident-reflect-<微信pid>.json`（`{pid, base, token, mode}`）只在反射实例存活期间存在，payload 卸载前自己删除，同样在 `cleanup_old` 豁免前缀内。 |
| 诊断材料 | `%TEMP%` 下的崩溃报告、运行日志 | 仅供本地排查，可能包含路径和正文，不自动归档。 |
| 用户导出与备份 | 快照、媒体目录、`dbbackup` 仓库、`catalog` 库与静态站点 | 保留用户指定位置，迁移工具不递归收集。`dbbackup` 仓库根与 `objects`/`media`/`.staging`/`logs`、`Catalog` 所在目录与库文件、静态站点导出 staging 目录（rename 后保留私有 ACL）均自动收紧为当前用户私有 DACL。 |

## 共享计数持久化与迁移规则（已实施）

1. 同一用户切换标准目录、便携目录和显式 `--data-dir` 后，读写的都是 `%LOCALAPPDATA%\WxLink\shared-state` 下同一份持久主本与 `%TEMP%` 镜像，不会按运行根拆成多份各自累加。
2. 更新与读取互斥通过 OS 文件锁完成（锁文件句柄关闭即释放锁，无「删锁重抢」自旋）。默认双文件模式固定锁顺序，写入在锁内完成 tmp 落盘（设私有 DACL）后原子替换。只读查询 `read` 使用 `create(false)` 打开已有锁（没有锁文件就不加锁直读），**绝不为了只读查询新建锁文件或状态文件**。
3. 状态 JSON 损坏时报错 fail-closed，绝不覆盖原文件；由临时文件 + `rename` 保证断电不留半截 JSON。
4. 已实施的配额预占（`reservations` 字段，`#[serde(default)]` 向后兼容旧 JSON）与发送限流原子预占（`try_reserve` / `RateReservation`）均在同一锁内「检查 + 占位」原子完成；进程崩溃遗留的配额预占 600 秒 TTL 自动清理。详细语义见[共享计数的更新规则](../RATE-LIMIT.md#共享计数的更新规则)与 [LLM 配额](../LLM-QUOTA.md#状态落盘)。
