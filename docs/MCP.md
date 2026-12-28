# MCP 服务器

> MCP 是**给 AI 客户端**的入口。它不自己注入微信：实时的读/写业务转发给 engine，
> 离线档案库查询则本地只读 Catalog；离线非聊天库（朋友圈、收藏夹、通讯录/好友、群成员、
> 撤回归档）也在 MCP 本地只读（`wx_vault_*`），另有 4 个实时非聊天库工具转发 engine 的零注入快照。

## 架构（v3）

```text
实时读：AI -> wxlink-mcp -> engine -> SQLCipher 数据库只读快照（不注入）
实时扩展读：AI -> wxlink-mcp -> engine（contacts/moments/favorites/group_members）-> 零注入只读快照（不注入）
离线读：AI -> wxlink-mcp -> catalog.sqlite（只读本地文件，不需要微信或 engine）
离线扩展读：AI -> wxlink-mcp -> dbbackup 明文对象 / 明文快照目录 / recall-archive.sqlite（本地 wx_vault_*，不经过 engine、不联网）
界面读：AI -> wxlink-mcp -> Windows UIA（当前桌面微信可见界面，外部只读，不注入）
写    ：AI -> wxlink-mcp -> engine -> payload --注入--> 微信（只有 Send 等写操作）
备用写：AI -> wxlink-mcp -> UIA 写草稿 + PostMessage（默认关闭隐藏，开启 [mcp].enable_uia_write 后过 allow/限流/审计，可能抢前台）
```

## 为什么改成客户端

旧版 MCP 直接调 `wxlink-core` 注入。问题是：

- GUI 也可能开着（它也注入）
- `wxlink-bot.exe` 也可能跑着（它也注入）

三者各自注入 → **各自跑一个监视线程 → 同一条消息被回复多次**。

现在注入能力只有 engine 有，MCP 只负责协议转换。2026-12-24 起，engine 内的
`read` / `sessions` / `search` / 监控及对应 MCP 查询走只读快照，不加载 payload；
`wx_send` 是写入路径才需要注入。状态里的 `read` 段或 `read.mode = readonly_snapshot`
可直接确认默认读取；原 `payload` / `injector` 字段只表示发送依赖（以及显式实验读取）。详见
[实时只读链路](READONLY.md)。

实验例外（**不推荐启用，实测会偶发失败且重查询伴随微信崩溃**）：仅启动 engine 时显式设 `WXLINK_READ_BACKEND=resident_payload` 且配置
`resident=true`，上面这些实时读（消息/会话/搜索/监控）才可能走常驻 payload；此时 `wx_status.read.mode =
payload_resident_experimental`、`injects=true`、带进程内 `stats`。后续 `stats` 追加 `attempts/retries/recovered_by_retry/busy_retries/seh_retries/retry_exhausted`，用于观察实验只读的忙库有界等待和 SEH 单次复核；合成测试通过。M19 只直接验证了CLI直连的正常路径/生命周期，未触发忙库/SEH恢复、未做engine/MCP长soak，仍不推荐启用。MCP 没有额外 opt-in 工具，不会自动降级/回退，AI 应以 `wx_status.read` 判断当前来源。CLI 直连的 `--resident-payload` 不影响 forwarded 到 engine 的工具。**例外固定项**：`wx_contacts` / `wx_moments` / `wx_favorites` / `wx_group_members` 这 4 个实时扩展只读工具不受该实验开关影响——它们固定调用 engine 的快照后端（`readonly_snapshot`），即使 engine 当前处于 `resident_payload` 模式也始终零注入。详见 [常驻 payload 读取实验](RESIDENT-READ-EXPERIMENT.md)。

## 工具分类

| 类别 | 工具 | 在哪实现 |
|---|---|---|
| 只读进程信息 | `wx_status` | **本地** —— engine 没跑也能回答（engine 在跑时附带 bot 状态） |
| 访问控制自查 | `wx_access_status` | **本地** —— 读 `access-policy.toml` 报告 MCP 主体 8 项生效权限、策略路径与损坏状态；永不被访问控制拦截 |
| 离线档案库 | `wx_catalog_conversations` / `wx_catalog_search` / `wx_catalog_timeline` / `wx_catalog_stats` | **本地** —— 只读已建好的 Catalog，不探测 engine、不加载 payload、不碰微信数据库 |
| 离线扩展库 | `wx_vault_moments` / `wx_vault_favorites` / `wx_vault_group_members` / `wx_vault_contacts` / `wx_vault_recalls`（5 个本地工具） | **本地** —— 只读 dbbackup 仓库最新明文对象、已解密快照目录或本地撤回归档；不探测 engine、不联网 |
| 实时扩展库与通讯录 | `wx_contacts` / `wx_moments` / `wx_favorites` / `wx_group_members` | 转发给 engine（op 分别为 `contacts` / `moments` / `favorites` / `group_members`）—— 固定走零注入 `readonly_snapshot` 实时快照，不加载 payload、不写备份仓库，无需先 `dbbackup` |
| 外部 UIA 界面 | `wx_uia_status` / `wx_uia_conversations` / `wx_uia_messages` / `wx_uia_search` / `wx_uia_open`（只读/导航，始终可用）；`wx_uia_draft` / `wx_uia_send`（写入，默认关闭且不在 `tools/list` 出现） | **本地** —— Windows UI Automation 读当前桌面微信，PostMessage 输入；不注入、不走 engine IPC；写工具开启后强制同一 `allow` 白名单、发送限流与审计 |
| MCP 推送机制 | `wx_watch_start` / `wx_watch_stop` / `wx_watch_status` / `wx_selftest_push` | **本地**（`wx_watch_*` 订阅 engine 的 `event:message`；`wx_selftest_push` 仅本地构造模拟消息） |
| bot 控制 | `wx_bot_start` / `wx_bot_stop` / `wx_bot_status` / `wx_bot_mute` / `wx_bot_test` / `wx_bot_mood` / `wx_bot_drafts` / `wx_bot_approve` / `wx_bot_reject` | 转发给 engine；其中 `status`/`drafts`/`approve`/`reject` 在 engine 不可达时回退到独立 bot 控制端点（仅连接未建立才回退，超时/拒绝绝不换进程重发） |
| 配置读写 | `wx_config_get` / `wx_config_set` | 转发给 engine |
| 其余全部 | `wx_search` / `wx_send` / `wx_read` / `wx_sessions` / `wx_tables` / `wx_backup` / `wx_export_*` | 转发给 engine |

## 外部 UIA 写入门控与审计（默认关闭）

- **默认安全配置 `[mcp].enable_uia_write = false`**：`wx_uia_send` 与 `wx_uia_draft` **不会出现在 `tools/list`**（`live` 构建默认只暴露 44 个工具；若开启访问控制且禁了 `send_message`，数量还会按禁用项再减），即使客户端拿着缓存的旧工具清单直接调用也会在本地被 `uia_write_disabled` 拒绝，**不碰桌面窗口**。这样 `wx_send` 因 `allow` 返回 `not_allowed` 后，AI 不会因为看到备用发送工具而自动改用 UIA 绕过白名单。
- **显式开启**：由用户在 `bot-config.toml` 手动写入：
  ```toml
  [mcp]
  enable_uia_write = true
  ```
  MCP 每次列工具/调用都读取该配置，改完无需重启 MCP 即可生效；开启后 `tools/list` 恢复全部 46 个工具（访问控制未另禁用时）。
- **开启后强制同一安全门禁**：
  - 两个写工具都检查 `bot-config.toml` 的 `allow`：显式 wxid（`wxid_`/`@chatroom` 等形状）按 `username` 精确反查，显示标题用零注入的只读快照反查 `contact.db` 得到去重候选 `wxid` 后核验身份（绝不加载 payload）。除 `allow` 含 `"*"` 通配外，**必须恰好解析出 1 个候选且该 `wxid` 在 `allow` 中**才放行，限流与审计也统一记该已验证 `wxid`（`allow` 中写昵称字符串本身不再放行）。同名多候选拒绝写入并要求唯一备注（返回 `uia_target_ambiguous`：「目标显示名对应多个联系人，请在微信中改用不重名的备注后重试」）；候选 0 个或未命中白名单返回 `not_allowed`，无有效标题返回 `uia_target_unknown`。
  - `wx_uia_send` 非 `dry_run` 前用与 engine 共享的原子限流预占检查 `rate-limit.toml`（含静音时段与频率窗口），成功送达或结果不确定（`uia_send_uncertain` 等非零副作用可确认的错误）计入窗口，确认零副作用的窗口不存在才回滚。`dry_run=true` 仍需开关和白名单（因为它也会写草稿），但不占发送限流。
  - `wx_uia_draft` 非空文本要求当前打开会话匹配 `allow`；`text=""` 清空草稿只需开关开启（安全清理），草稿操作不占发送限流。
  - UIA 不注入、不用 RVA 偏移，故不适用 engine 的 DLL 版本护栏；MCP 手动调用与手动 `wx_send` 一样不经过 bot 的 `draft_mode` 草稿队列（bot 自动回复审批队列仍由 bot 自己管）。发送审计统一写入 `<运行根>/data/send-audit.jsonl`（engine 真发/预检与 UIA 写入共用：只记目标、SHA-256 与长度、结果码，不记正文明文；8 MiB 滚动到 `.1`，目录私有 DACL）。
- **安全边界如实说明**：访问控制默认关闭（`access-policy.toml` 不存在或 `enabled=false`）时，文件开关防的是**误用和自动回退**，单靠它仍挡不住恶意 AI 调 `wx_config_set` 改开关；**开启访问控制后**（见下节），`mcp.change_policy` 默认 `false`，AI 用 `wx_config_set` 放宽 `allow` 白名单、打开 `enable_uia_write`、关掉 `draft_mode` 或开启 `resident` 都会被 `access_denied` 拦下且文件不变。即便如此，纯配置门禁也不防同一 Windows 用户下的恶意进程直接改磁盘文件；把 MCP 宿主给不可信 Agent 用时，仍应在客户端宿主侧配置工具白名单，只暴露只读工具。本机操作者直接执行的 CLI `wxlink uia send` 不受 `[mcp]` 开关限制（开启访问控制后受 `send_message` 能力约束）；CLI `wxlink send`（含直连）则始终检查 `bot-config.toml` 的 `allow` 白名单与限流。

## 访问控制（CLI / MCP / GUI / 管道共用一份策略）

访问控制策略单独存在 `access-policy.toml`（默认与 `bot-config.toml` 同目录，环境变量 `WXLINK_ACCESS_POLICY` 可覆盖），由 `wxlink_paths::access` 一套判定函数同时服务 CLI、MCP、engine 命名管道与 GUI 配置窗口第 7 分类「访问控制」。完整映射表、损坏修复安全模式、审计字段与安全边界见 [访问控制说明](ACCESS-CONTROL.md)。

- **默认 `enabled = false`（含策略文件不存在）**：不额外拦截、不隐藏任何工具，保持原有行为；默认规则下即便开启 `enabled = true`，也只有 `change_policy` 对 `mcp`/`other` 默认关闭，其余能力默认开启。
- **`tools/list` 与 `tools/call` 双拦截**：被禁的非豁免工具从 `tools/list` 隐藏（改完策略文件下次列工具即生效，无需重启 MCP）；拿旧清单硬调返回 `isError=true`，内容 `code` 为 `access_denied`（策略文件损坏时为 `access_policy_broken`），`message` 给出中文原因和策略文件路径。
- **永远可用、永不隐藏**：`wx_status`、`wx_access_status`（返回策略开关/损坏状态、MCP 8 项生效能力布尔与中文说明）与 `wx_bot_status`（只读 bot 状态）。`wx_send` 的 `dry_run=true` 豁免访问门禁（仍查 `allow` 白名单）。
- **`wx_config_set` 防自我提权**：先查 `manage_config`；`save=true` 且放宽安全项（`allow` 新增 `"*"` 或新增目标、`enable_uia_write` 关→开、`draft_mode` 开→关、`resident` 关→开）时还必须过 `change_policy`。收窄 `allow`、普通字段修改与 `save=false` 纯校验不受 `change_policy` 限制。
- **来源透传与二次校验**：MCP 发给 engine 的请求统一带 `client_origin="mcp"`，engine 在 `dispatch_from` 与只读 `read_pool` 分发处再查一次，防止绕过 MCP 本地门直连管道。
- **审计**：`audit_enabled=true` 时记录拒绝项（以及策略启用后非轮询工具的准入放行）到 `access-audit.jsonl`，只记时间/主体/能力/工具名/目标标识/结果码，不记正文与搜索词，8 MiB 滚动一次。

## 工具表（全部 46 个）

> 声明契约共 46 个工具；`[mcp].enable_uia_write` 默认 `false`，此时 live 版 `tools/list` 实际暴露 44 个（隐藏 `wx_uia_send` / `wx_uia_draft`），开启 UIA 写后为 46 个（以上均为访问控制默认未启用时；启用访问控制后另按禁用项过滤）；纯离线构建（`--no-default-features`）暴露 11 个本地工具（`wx_status`、`wx_access_status`、4 个 `wx_catalog_*`、5 个 `wx_vault_*`）。

| 工具 | 参数 | 干什么 | 转发 |
|---|---|---|---|
| `wx_status` | — | 微信在不在、engine 在不在、`read` 是否为零注入只读快照、发送所需 payload/injector 是否就绪；engine 在跑时带 `bot` 段 | 本地 |
| `wx_access_status` | — | 只读查看访问控制总开关、策略路径/是否存在/损坏错误、MCP 主体 8 项生效权限与中文提示；永不被访问控制隐藏或拒绝 | 本地 |
| `wx_search` | `keyword`, `limit?` | 按关键字搜 `contact`（匹配 alias/备注/昵称/username(wxid)，不过滤好友类型，返回轻量结果） | engine |
| `wx_send` | `target`, `text`, `dry_run?` | 发消息（写入链路，需要 payload 注入；白名单只来自配置） | engine |
| `wx_read` | `target`, `limit?` | 从只读快照读会话历史，自动跨库合并，不注入 | engine |
| `wx_sessions` | `limit?`, `include_empty?`, `refresh?` | 从只读快照列最近活跃会话（不查 SessionTable、不注入） | engine |
| `wx_contacts` | `kind?`, `query?`, `limit?`, `offset?` | 实时按语义分类只读通讯录/好友（默认 `kind="friend"` 只列真实好友、排除 `local_type=3` 缓存），带 `local_type/category/member_count` | engine（`contacts` op，固定零注入快照） |
| `wx_moments` | `query?`, `user?`, `after_time?`, `before_time?`, `days?`, `limit?`, `offset?` | 实时只读朋友圈时间线（`SnsTimeLine`），支持正文/分享标题/链接搜索、作者/时间过滤与脱敏媒体元数据 | engine（`moments` op，固定零注入快照） |
| `wx_favorites` | `query?`, `type?`, `tag?`, `after_time?`, `before_time?`, `days?`, `limit?`, `offset?` | 实时只读收藏夹（`fav_db_item`），解析标签/链接/文件/位置，带 `contacts_available` 降级标记 | engine（`favorites` op，固定零注入快照） |
| `wx_group_members` | `group`, `limit?`, `offset?` | 实时只读群成员列表（群 wxid 或唯一精确群名/备注），返回 `group_nick` 与按 `contact.id` 关联的显示名 | engine（`group_members` op，固定零注入快照） |
| `wx_catalog_conversations` | `db_path?`, `search?`, `source_id?`, `limit?`, `offset?` | 离线列档案库里有消息的会话；可按显示名/wxid/来源标签过滤并分页 | 本地只读 Catalog |
| `wx_catalog_search` | `db_path?`, `query`, `conversation_id?`, `source_id?`, `kinds?`, `after_time?`, `before_time?`, `days?`, `limit?`, `offset?` | 离线跨来源、跨年份检索消息正文/引用/发送人/会话名，从新到旧 | 本地只读 Catalog |
| `wx_catalog_timeline` | `db_path?`, `conversation_id`, `kinds?`, `after_time?`, `before_time?`, `days?`, `order?`, `limit?`, `offset?` | 离线读单个会话时间线；`order=asc` 从早到晚（默认）或 `desc` 从新到旧 | 本地只读 Catalog |
| `wx_catalog_stats` | `db_path?` | 离线统计总数、消息时间跨度、类型分布和各来源计数；不返回正文 | 本地只读 Catalog |
| `wx_vault_moments` | `vault_path?`, `query?`, `user?`, `after_time?`, `before_time?`, `days?`, `limit?`, `offset?` | 离线读朋友圈时间线（sns.db），含分享标题/链接等字段，query 也匹配分享标题/描述/链接 | 本地只读扩展库 |
| `wx_vault_favorites` | `vault_path?`, `query?`, `type?`, `tag?`, `after_time?`, `before_time?`, `days?`, `limit?`, `offset?` | 离线读收藏夹（favorite.db），带 `contacts_available`、严格 XML/schema 校验与脱敏 | 本地只读扩展库 |
| `wx_vault_group_members` | `vault_path?`, `group`, `limit?`, `offset?` | 离线读群成员目录（群 wxid 或唯一精确群名/备注，按 contact.id 关联），报告未解析人数 | 本地只读扩展库 |
| `wx_vault_contacts` | `vault_path?`, `kind?`, `query?`, `limit?`, `offset?` | 离线按分类只读通讯录/好友目录（8 类 kind，默认 friend 排除 local_type=3 群缓存） | 本地只读扩展库 |
| `wx_vault_recalls` | `archive_path?`, `query?`, `session?`, `source?`, `after_time?`, `before_time?`, `days?`, `limit?`, `offset?` | 离线查本地撤回归档（tip 提示命中 / diff 消失差集），从新到旧 | 本地只读扩展库 |
| `wx_uia_status` | `hwnd?` | 外部 UIA 读主窗口状态、当前会话、草稿摘要、按钮/浮层/前台 | 本地 UIA（不注入） |
| `wx_uia_conversations` | `hwnd?` | 外部 UIA 列当前可见会话（标题/摘要/时间/免打扰/选中/位置） | 本地 UIA 只读 |
| `wx_uia_messages` | `history_pages?`, `pause_ms?`, `hwnd?` | 外部 UIA 读当前会话可见消息；可选投递滚轮聚合历史并滚回最新 | 本地 UIA 只读/投递滚轮 |
| `wx_uia_search` | `keyword`, `hwnd?` | 实时搜索并返回功能项/聊天记录命中；随后清空并关闭浮层 | 本地 UIA＋PostMessage |
| `wx_uia_open` | `conversation`, `hwnd?` | 按显示标题精确搜索并用 Legacy 默认动作打开，确认主面板标题 | 本地 UIA＋PostMessage |
| `wx_uia_draft` | `text`, `hwnd?` | （默认关闭，需 `enable_uia_write=true` 才暴露）写/清当前普通聊天草稿并读回，不发送；非空文本过 `allow`、清空草稿只需开关；会激活微信到前台 | 本地 UIA 写入（门控+审计） |
| `wx_uia_send` | `target`, `text`, `dry_run?`, `overwrite_draft?`, `hwnd?` | （默认关闭，需 `enable_uia_write=true` 才暴露）外部备用发送：强制 `allow` 白名单、非 dry_run 原子限流预占与审计；`uia_send_uncertain` 禁止自动重试 | 本地 UIA＋PostMessage（门控+限流+审计） |
| `wx_tables` | `db` | 列某个库的表和行数 | engine |
| `wx_backup` | `out_path`, `target?/db?/table?`, `format?`, `include_media?`, `incremental?`, `overwrite?`, `after_time?`, `before_time?`, `senders?`, `kinds?`, `img_key?`, `xwechat_dir?`（`after_time?/before_time?` 支持 Unix 秒整数或日期字符串） | 转发给 engine，由 engine 默认在零注入只读快照后端执行并导出明文 SQLite/HTML/Markdown/JSON/CSV（含 `_wxlink_*` 与 `decoded_messages`；实验读模式以 `wx_status.read` 为准） | engine |
| `wx_export_start` | `out_path`, `targets?/target?/from_db?`, `format?`, `include_media?`, `incremental?`, `overwrite?`, `after_time?`, `before_time?`, `senders?`, `kinds?`, `img_key?`, `xwechat_dir?` | 启动后台批量/多格式导出（HTML/MD/JSON/CSV/SQLite）与本地媒体解密 | engine |
| `wx_export_status` | — | 查询后台导出任务进度、行数与最终报告/错误 | engine |
| `wx_export_cancel` | — | 取消正在运行的后台导出任务 | engine |
| `wx_watch_start` | `targets`, `skip_self?` | 注册 MCP 自己的具名推送订阅并转发 engine 只读快照事件，不注入、不影响 bot 订阅的会话 | engine 具名订阅 + 本地过滤 |
| `wx_watch_stop` | — | 停止本 MCP 推送并只撤销本推送订阅（**不会**停掉 bot 或其它客户端的监控） | engine 具名订阅 + 本地转换 |
| `wx_watch_status` | — | 查推送状态 | 本地 |
| `wx_selftest_push` | `text?`, `group?` | 构造模拟入站消息自测推送通路（需 `WXLINK_ALLOW_SELFTEST=1`） | 本地 |
| `wx_bot_start` | `live?` | 启动自动回复，默认 **dry-run**；已有独立 bot 运行时返回 `bot_runner_busy` 不双开 | engine |
| `wx_bot_stop` | — | 停止自动回复（幂等），持久化停止意图，重启 engine 不会自动拉回 live | engine |
| `wx_bot_status` | — | `running/live/received/sent/drafted/skipped/failed/dry_runs/drafts_pending/draft_mode` + 静音/接管状态 + `source` 输入源订阅覆盖情况 | engine（不可达时回退独立 bot 端点） |
| `wx_bot_mute` | `target`, `muted?`, `clear_takeover?` | 单会话静音开关 / 解除人工接管倒计时 | engine |
| `wx_bot_test` | `text`, `target?`, `sender?`, `is_group?`, `mode?`, `include_images?` | 沙盒试算：`mode="context_only"` 只返回门禁判定 `gate` 与完整上下文 `messages_preview`（**不调模型、不计配额、不改记忆账本**）；默认 `mode="reply"` 调真实模型试回（**会计配额**，不发微信、不改持久记忆账本，返回 `llm_enabled`/`failure` 说明真实结果）；`include_images=true` 在已开多模态时读取目标会话最近本地图片像素附带试看，返回 `images_attached` 标明实际附图张数 | engine |
| `wx_bot_mood` | `action?`, `target?`, `nickname?`, `mood?`, `fact?`, `index?` | 查看/修改心情与长期记忆（实例化 MoodStore，只读 `get` 不插入默认项） | engine |
| `wx_bot_drafts` | — | 列出 `draft_mode` 待审批回复队列（只读；含 `status`、`last_error`、`newer_incoming_count`/`stale` 新鲜度提示） | engine（不可达时回退独立 bot 端点） |
| `wx_bot_approve` | `id`, `edited_text?` | 批准并发送一条草稿（可选改字 `edited_text`；先持久化认领防并发双发，走统一真发白名单/护栏/限流/常驻，成功才出队并广播更新与记录心情，失败退回待审） | engine（engine 未运行时经独立 bot 控制端点路由） |
| `wx_bot_reject` | `id` | 丢弃一条草稿，不发送（正在审批发送中的草稿拒绝返回错误） | engine（同上路由） |
| `wx_config_get` | — | 配置 TOML 原文 + 校验结果 | engine |
| `wx_config_set` | `text`, `save?` | 写配置（校验失败绝不落盘；开启访问控制后受 `manage_config` 约束，`save=true` 放宽 `allow`/`enable_uia_write`/`draft_mode`/`resident` 还须 `change_policy`） | engine |

> 工具的权威定义在 `crates/wxlink-mcp/src/tools.rs`；有文档一致性测试
> （`crates/wxlink-mcp/tests/doc_lint.rs`）保证本表与实现不漂移。

## 离线 Catalog 工具（不需要微信或 engine）

这四个工具读的是已经由 `wxlink catalog init/ingest/import` 或 GUI“聊天档案”建好的
**派生档案库**，不是实时微信库。微信没开、engine 没跑时也能用；MCP 只做只读查询，
不解析快照、不导入、不修改规则，也不会自动建库。

路径优先级：

1. 工具参数 `db_path`；
2. 环境变量 `WXLINK_CATALOG_DB`；
3. WxLink 当前数据目录下的 `catalog/catalog.sqlite`（与 GUI 默认位置一致）。

路径不存在返回 `catalog_unavailable`，损坏或不是 WxLink Catalog 返回 `catalog_invalid`；
参数类型/范围写错走 JSON-RPC `-32602`。**任何失败都不会创建目录、空库、`-wal/-shm`。**
库已存在时用只读连接；没有未合并 WAL 时走 immutable URI，绝不改数据库字节。
正在被 GUI/CLI 写入的 Catalog 有 `-wal` 时会读到已提交的新帧，但 MCP 自己不写。

典型流程：

```text
wx_catalog_stats（看总量、覆盖年份、来源 id）
  -> wx_catalog_conversations（找 conversation_id / 按来源筛选）
  -> wx_catalog_search（跨年、跨来源找关键词）
  -> wx_catalog_timeline（按 conversation_id 细读，或用 before_time / after_time 截上下文）
```

行为边界：

- `wx_catalog_search` 的 `query` 必填且不能为空白，对正文、引用、发送人显示名、会话显示名做
  **不区分大小写的子串匹配**；不是分词全文索引、正则或语义检索。每条命中带 `conversation_id`
  与 `create_time`，可直接拿去读时间线。
- 时间筛选两端都包含；`after_time`/`before_time` 支持 Unix 秒整数、`YYYY-MM-DD` 和
  `YYYY-MM-DD HH:MM:SS`；`days=N` 表示最近 N 天，同时给 `after_time` 时取更近的下界。
- `wx_catalog_timeline` 必须给 `conversation_id`，只读一个会话；不存在的编号返回
  `conversation_not_found`，不伪装成空历史。默认 `order=asc`，也可 `desc`。
  `limit/offset` 按返回顺序分页。
- 搜索默认 50 条、最大 500；时间线默认 100 条、最大 500；会话默认 100 条、最大 1000。
  三者都用 `has_more` 表示还有没有下一页。
- `wx_catalog_stats` 额外给 `first_message_time/last_message_time`（附可读文本）、
  `message_kinds` 与 `by_source`，用于判断实际覆盖范围；不返回消息正文。

实测可直接用 stdio 在 engine 未运行时调：

```powershell
$req = '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"wx_catalog_stats","arguments":{"db_path":"D:\\WxCatalog\\catalog.sqlite"}}}'
$req | .\target\release\wxlink-mcp.exe
```

## 离线扩展库工具（不需要微信或 engine）

MCP 的五个 `wx_vault_*` 直接读取 `dbbackup` 备份仓库 `manifest.json` 中 `latest` 指向的
明文对象，或已摆好相对路径的明文 `.db` 快照目录，补齐朋友圈、收藏夹、群成员目录、
通讯录/好友目录和本地撤回归档；不需要 engine，不加载 payload，不取密钥，不重新解密。
注意 `wxlink decrypt` 与 `wxlink dbbackup restore` 产出的是单个 `.db` 文件；作为目录输入时，
指由这些文件还原后按相对路径摆好的明文 `.db` 目录（或任意含 `sns/sns.db`、`contact/contact.db`
等文件的明文快照目录）。实现与限制见 [离线扩展库](VAULT.md)。

路径与错误：

- `vault_path` 可以是备份仓库目录、仓库里的 `manifest.json` 或明文快照目录。省略时先看
  `WXLINK_VAULT`，再看 `<WxLink 数据目录>/backups/wechat-db`。快照目录同时接受
  `contact/contact.db` 这种分目录结构和顶层 `contact.db`。`dbbackup run` 需显式 `--out` 指向
  默认离线目录（或设置 `WXLINK_VAULT`、调用时传 `vault_path`），否则备份到自定义目录后默认路径找不到。
  另外，若某次 `dbbackup` 某库 `no_key`/`error`，仓库会保留旧的 `latest` 对象：Vault 只读 `manifest.json`
  里 `latest` 指向的快照，不自动重解密、也不保证实时；要最新数据请用实时 `wx_contacts` / `wx_moments` / `wx_favorites` / `wx_group_members`。
- `wx_vault_recalls` 的 `archive_path` 是**另一种输入**：它读 `wxlink vault recall-sync`
  生成的本地撤回归档（也兼容 Popcornnnnnnnn/wechat-mcp 的 `RecallArchive` 表结构）。
  省略时先看 `WXLINK_RECALL_ARCHIVE`，再看 WxLink 数据目录下 `catalog/recalls.sqlite`。
- 参数类型、范围（如 `limit=0` 或超上限、`limit` 传字符串/浮点）或时间格式错误、`after_time > before_time`、
  非法 `kind` 直接返回 JSON-RPC `-32602`。
  备份仓库/目标库/对象缺失是 `vault_unavailable`（`isError=true` content），损坏或 schema/必需列不符是 `vault_invalid` /
  `vault_schema_invalid`；群不存在是 `group_not_found`；群名/备注命中多个不同群属于歧义参数错误
  （库层 `InvalidArgument` 映射为 `isError=true`、`code="vault_query_failed"`）；撤回归档缺失是
  `recall_archive_unavailable`。这些失败不创建目录、空库或 `-wal/-shm`。

五个工具的行为边界：

- `wx_vault_moments`：读 `SnsTimeLine`，按 `create_time DESC, tid DESC` 从新到旧。`query`
  对正文、分享标题（`share_title`）、分享描述（`share_desc`）、分享链接（`share_url`）、昵称、wxid 做
  不区分大小写子串匹配；`user` 是作者 wxid/昵称精确匹配；`after_time`/`before_time` 按 XML `createTime`
  两端包含，`days` 与 `after_time` 同给取更近下界。返回除原有字段外含 `content_type`、`share_title`、
  `share_desc`、`share_url`、`is_top`、`private`，`location` 含 `name`/`address`，媒体含 `title`（并对
  `<mediaType>`/`<thumbUrl>` 做回退）。分享 URL 保留文章参数（如 `__biz`、`mid`），去掉 `chksm`/签名参数与
  fragment；`token` / `key` / `enc_key` 和原始 XML 永不返回。采用严格 XML 解析：截断、标签错配、尾部垃圾、
  坏 XML 或缺 `TimelineObject` 的行跳过并计入 `skipped_malformed`，半条不当正常帖。默认 20 条最大 200
  （MCP 层 `limit` 严格 `1..=200`）。schema 参数 `vault_path?`、`query?`、`user?`、`after_time?`、
  `before_time?`、`days?`、`limit?`、`offset?`；返回 `ok/read_only/tool/vault_path/mode/db_name/query/total/returned/limit/offset/has_more/skipped_malformed/posts`。
- `wx_vault_favorites`：读 `fav_db_item`，合并数据库标签绑定与 XML 内联标签；解析标题、
  描述、链接、文件/位置/音乐、子条目，并把 `fromusr` / `realchatname` 用 `contact.db`
  还原成显示名，同时返回 `contacts_available` 布尔（`contact.db` 可读且成功解析联系人为 `true`，降级时为 `false`，发送人显示名退回 wxid）。`source` 来源名支持 `datasrcname` 回退；`query` 搜标题/描述/标签/URL/来源/发送人/会话；`type` 支持
  text/image/voice/video/link/location/music/file/chat_log/app_msg/chat_record/note/miniprogram
  或整数；`tag` 为不区分大小写子串；`after_time`/`before_time` 按 `update_time` 两端包含，`days` 取最近 N 天。
  必需列 `local_id`/`type`/`update_time`/`content` 任一缺失报 `vault_schema_invalid`。URL 去掉签名/密钥参数
  （如 `chksm`）与 fragment，`stream_weburl` 的文章参数保留；CDN `datakey`/`thumbkey` 与原始 XML 绝不外传。
  严格 XML 解析下截断/标签错配使条目 `parse_error=true`（保留 id/时间）；带 BOM 或非冒号乱前缀的疑似 XML
  绝不把原始 XML 泄进 `description`/`text`，而是回退 `parse_error=true` 不留原文（只有不含 `<` 的纯文本才回退
  `description`）。默认 20 条最大 500（MCP 层 `limit` 严格 `1..=500`）。schema 参数 `vault_path?`、`query?`、
  `type?`、`tag?`、`after_time?`、`before_time?`、`days?`、`limit?`、`offset?`；返回顶层字段为
  `ok/read_only/tool/vault_path/mode/db_name/query/total/returned/limit/offset/has_more/contacts_available/favorites`，
  其中 `contacts_available` 反映本次 `contact.db` 是否成功用于联系人还原。
- `wx_vault_group_members`：`group` 必填，支持群 wxid（`chat_room.username`）或**唯一精确匹配**的
  群名/备注（`contact.nick_name`/`contact.remark`）；命中多个不同群报参数歧义错误，找不到返回 `group_not_found`。
  返回的 `group` 是解析出的真实群 wxid。成员 `username` 只按 `contact.id = member_id` 关联（**不再使用
  `name2id.rowid` 交叉还原**）；成员项新增 `group_nick`（群昵称），`display_name` 优先级为
  `备注 > 群昵称 > 昵称 > alias > wxid > member_id`；`is_owner` 按群主 wxid 判定；`username` 为空的成员计入
  `unresolved_count` 并保留 `member_id`。默认 100 条最大 1000（MCP 层 `limit` 严格 `1..=1000`）。schema 参数
  `vault_path?`、`group`、`limit?`、`offset?`；返回 `ok/read_only/tool/vault_path/mode/db_name/group/owner/total/unresolved_count/returned/limit/offset/has_more/members`。
- `wx_vault_contacts`：读 `contact.db` 的 `contact` 与 `stranger` 表，本地按语义分类只读通讯录/好友。
  参数：`vault_path?`（非空字符串，可选）、`kind?`（默认 `"friend"`，trim 且不区分大小写，8 个合法值）、
  `query?`（string，默认 `""`）、`limit?`（integer `1..=500`，默认 50，0 或超界报 `-32602`）、`offset?`（integer `>=0`，默认 0）。
  `kind` 八种取值（离线库层对 `stranger` 表行与 `contact` 行分别打 `source_table`）：
  - `friend`（默认）：真实个人好友——`local_type=1` 且 `flag & 1 != 0` 且 `delete_flag = 0`，且排除群
    （`@chatroom`）、公众号（`gh_`）、企业微信/openim（`@openim`）；明确排除 `local_type=3` 的非好友群成员缓存。
  - `group`：群聊（`@chatroom`）；`official`：公众号（`gh_`）；`openim`：企业微信（`@openim`）。
  - `stranger`：`stranger` 表中的陌生人。
  - `cached`：`contact` 表中 `local_type=3` 的非好友群成员缓存。
  - `other`：其余未分类 `contact` 行（如 `local_type=0`）。
  - `all`：`contact` 全部 + `stranger` 表去重合并，每行带 `category`。
  `query` 对显示名/昵称/备注/alias/wxid 做不区分大小写子串匹配；结果按 `display_name`（不区分大小写）再按
  `username` 升序。返回顶层含 `ok=true`、`read_only=true`、`tool="wx_vault_contacts"`、`vault_path`、`mode`
  （`backup`/`snapshot`）、`db_name="contact/contact.db"`、`kind`、`query`、`total`、`returned`、`limit`、`offset`、
  `has_more`、`contacts`；每个联系人含 `id`、`username`、`alias`、`nick_name`、`remark`、`display_name`、
  `local_type`、`flag`、`verify_flag`、`delete_flag`、`category`、`is_friend`、`is_group`、`in_chatroom`、`owner`、
  `member_count`、`source_table`。注意 `stranger` 表的 `id` 与 `contact.id` 是不同命名空间，不能跨表当同一个 id 用。
  缺 `contact.db` 报 `vault_unavailable`，缺必需列报 `vault_schema_invalid`（均为 `isError:true` content）。
- `wx_vault_recalls`：只查归档，不做实时监听。`query` 搜正文/发送人/session/chatroom_id，
  `session` 精确匹配 session 或 chatroom_id，`source` 只能 `tip` 或 `diff`；默认 50 条最大 500。
  只输出已脱敏的媒体路径，本机绝对路径与带令牌的远程媒体地址置空。

媒体解密与撤回归档写入由 CLI 显式完成（MCP 这五个工具保持只读）：

```powershell
# 离线按分类查真实好友或找群 wxid（也可省略 --vault 的 MCP 对应工具用 vault_path）
wxlink vault contacts --vault D:\WxBackup --kind friend --limit 50
wxlink vault contacts --vault D:\WxBackup --kind group --query "技术"

# 只解密现有本地缓存，不联网补拉，不覆盖已有输出
wxlink vault decrypt-moment --vault D:\WxBackup --tid 8001 --input D:\cache\media.bin --output D:\out\moment.jpg

# 对备份快照做一次双信号扫描；首次建立基线，之后由计划任务或备份后手动执行
wxlink vault recall-sync --vault D:\WxBackup --archive D:\WxCatalog\recalls.sqlite
```

`recall-sync` 的两个信号与参考实现一致：撤回提示的 `newmsgid` 精确命中原文记为 `tip`；
两次同步间按 `(session, server_id)` 消失的消息记为 `diff`。**首次同步只能建基线，不能
凭空恢复更早的删除**；它不是常驻监听器，覆盖范围取决于同步频率。会话突然清空会跳过
差集，滚动窗口达到 1000 条时早于当前最旧消息的消失项也跳过，避免把清理/窗口移动误报为撤回。

## 实时扩展读取工具（通讯录/朋友圈/收藏夹/群成员，不需要离线备份）

`wx_contacts`、`wx_moments`、`wx_favorites`、`wx_group_members` 这 4 个工具与
`wx_tables`（列表和行数）、`wx_search`（按关键字轻量搜 `contact`，不过滤好友类型）一样**都经 engine 命名管道**执行，
分别转发为 `contacts`、`moments`、`favorites`、`group_members` 四个 op，但返回的是解析后的语义模型而非裸表行。

共同保证：

- **始终零注入**：engine 侧这 4 个 op 固定使用零注入 `readonly_snapshot` 快照后端。即使 engine 被切到实验
  `resident_payload` 模式（`wx_status.read.mode = payload_resident_experimental`），这 4 个工具也依然走零注入快照，
  不加载 payload、不发送消息、不写 `dbbackup` 备份仓库，也**不需要用户先备份**。
- **生命周期**：需要 engine 正在运行；查询时由 engine 解密出临时明文快照并在用完后自动清理（engine 退出时也会清理残留临时快照）。
  MCP 只做参数严格校验与协议转发，绝不自己直连 core 或回退到本地离线目录。
- **分页/时间参数严格校验**：实时工具的 `limit` 超界或为 `0`（包括字符串、浮点、负数）会报参数错误（MCP 返回 JSON-RPC `-32602`；
  绕过 MCP 直接给 engine 发错参数则返回 `bad_params`）。`offset` 必须 `>=0`，`days` 必须 `>=1`，同样拒绝字符串/浮点。
  `after_time`/`before_time` 支持 Unix 秒整数或 `YYYY-MM-DD` / `YYYY-MM-DD HH:MM:SS` 非空字符串；解析后若原始 `after_time > before_time`
  直接拒绝（即使同时给了 `days`）。`days` 由 MCP 原样把天数整数透传给 engine，由 engine 按执行时刻计算最近 N 天下界，与 `after_time` 取更近者。
- **错误分层**：参数不合法时 MCP 层直接返回 JSON-RPC `-32602`（不会连 engine）。engine 返回的业务/快照错误则包成
  `isError: true` 的工具结果 content（`ok: false`），其 `code` 可能是：
  - `engine_unavailable`：engine 未运行或冷连接时管道不可达；
  - `internal`（`message` 以 `通信失败` 开头）：engine 在本次调用前已被 MCP 长连接缓存复用、随后中途退出或断管。按底层 `CallError::Transport` 安全约定，已发出的请求结果未知时**绝不自动重连重发**；坏连接当次已丢弃，紧接着重试一次会建立新连接并返回 `engine_unavailable`（可只读重试，写操作必须先核实状态）；
  - `snapshot_unavailable`：快照或 SQLCipher 密钥不可用（如取不到 `contact.db`/`sns.db` 快照）；
  - `group_not_found`：`group` 指定的群不存在；
  - `bad_params`：engine 侧拒绝的参数（例如群名/备注精确匹配到多个不同群、同名歧义）；
  - `schema_invalid`：目标库缺必需表或必需列；
  - `database_error`：数据库损坏/不是有效明文 SQLite、SQLite 读取失败或扩展库内部查询错误。

### `wx_contacts`：实时通讯录/好友目录

按语义分类浏览实时通讯录与好友，每项带 `local_type`、`category`、`is_friend`、`is_group` 等分类信息。
与 `wx_search` 的区别：`wx_search` 只按关键字搜 `contact` 且不过滤好友类型、返回轻量结果；`wx_contacts` 按下面 8 类语义分类列出并附带群成员数等字段。

| 参数 | 类型 | 必填 | 默认值 / 约束 | 说明 |
|---|---|---|---|---|
| `kind` | string | 否 | 默认 `"friend"`；枚举 `friend`/`group`/`official`/`openim`/`stranger`/`cached`/`other`/`all`（大小写不敏感） | `friend`=真实好友（`local_type=1` 且 `flag&1!=0` 且 `delete_flag=0`，非群/公众号/openim，排除 `local_type=3` 群成员缓存）；`group`=群聊（`@chatroom`）；`official`=公众号（`gh_`）；`openim`=企业微信（`@openim`）；`stranger`=`stranger` 表陌生人；`cached`=`local_type=3` 非好友群成员缓存；`other`=其余未分类 `contact` 行；`all`=`contact` 全部 + `stranger` 去重合并（每行带 `category`） |
| `query` | string | 否 | 默认 `""` | 对显示名/昵称/备注/alias/wxid 做不区分大小写子串匹配 |
| `limit` | integer | 否 | 默认 `50`，`1..=500` | 本页最多返回条数；0 或超界报 `-32602` |
| `offset` | integer | 否 | 默认 `0`，`>=0` | 翻页偏移 |

排序为 `display_name`（不区分大小写）升序，再按 `username` 升序。返回含 `ok/read_only/source="readonly_snapshot"`、
`kind/query/total/returned/limit/offset/has_more/contacts`；每个元素含 `username/alias/nick_name/remark/display_name/local_type/flag/verify_flag/delete_flag/category/is_friend/is_group/in_chatroom/owner/member_count/source_table` 等（`source_table` 区分 `contact` 与 `stranger`）。示例（工具内层 JSON）：

```json
{
  "ok": true,
  "read_only": true,
  "source": "readonly_snapshot",
  "kind": "friend",
  "total": 1,
  "returned": 1,
  "limit": 50,
  "offset": 0,
  "has_more": false,
  "contacts": [
    {
      "username": "wxid_demo1",
      "alias": "ali1",
      "nick_name": "Alice",
      "remark": "老张",
      "display_name": "老张",
      "local_type": 1,
      "flag": 1,
      "category": "friend",
      "is_friend": true,
      "is_group": false,
      "in_chatroom": false,
      "owner": "",
      "member_count": null,
      "source_table": "contact"
    }
  ]
}
```

### `wx_moments`：实时朋友圈时间线

读实时 `sns.db` 的 `SnsTimeLine`（不经 `wx_vault_*` 离线目录），按 `create_time DESC, tid DESC` 排序，`createTime` 时间边界两端包含。

| 参数 | 类型 | 必填 | 默认值 / 约束 | 说明 |
|---|---|---|---|---|
| `query` | string | 否 | 默认 `""` | 匹配正文、分享标题、分享描述、分享链接、昵称、wxid（不区分大小写子串） |
| `user` | string | 否 | 可选 | 作者 wxid 或昵称精确匹配（trim 后为空视为未传） |
| `after_time` | integer 或 string | 否 | 可选 | 时间下界（包含）：Unix 秒整数或 `YYYY-MM-DD` / `YYYY-MM-DD HH:MM:SS` |
| `before_time` | integer 或 string | 否 | 可选 | 时间上界（包含），格式同 `after_time`；不能早于 `after_time` |
| `days` | integer | 否 | `>=1` | 最近 N 天；与 `after_time` 同给取更近下界（engine 执行时刻计算） |
| `limit` | integer | 否 | 默认 `20`，`1..=200` | 本页条数 |
| `offset` | integer | 否 | 默认 `0`，`>=0` | 翻页偏移 |

返回含 `"ok": true, "read_only": true, "source": "readonly_snapshot"` 及 `total/returned/limit/offset/has_more/skipped_malformed/posts`。
`posts` 每项含 `tid`（有符号 i64，**可能为负**）、`id`、`user_name`、`nickname`、`text`、`create_time`、`time_text`、
`content_type`、`share_title`、`share_desc`、`share_url`、`is_top`、`private`、`media`（含 `title` 等）和 `location`（含 `name`/`address`）。
`query` 也会匹配 `share_title/share_desc/share_url`。严格 XML 解析下截断、标签错配或尾部垃圾的半条 XML 不当正常帖，计入 `skipped_malformed`。
URL 脱敏时保留公众号文章参数（如 `__biz`、`mid`），剥掉 `chksm` 等签名参数与 fragment；绝不返回 CDN `token`/`key`/`enc_key` 或原始 XML。示例：

```json
{
  "ok": true,
  "read_only": true,
  "source": "readonly_snapshot",
  "total": 1,
  "returned": 1,
  "limit": 20,
  "offset": 0,
  "has_more": false,
  "skipped_malformed": 0,
  "posts": [
    {
      "tid": -100,
      "id": "100",
      "user_name": "wxid_demo1",
      "nickname": "Alice",
      "text": "周末随拍",
      "create_time": 1700000000,
      "time_text": "2023-11-14 22:13:20",
      "content_type": 3,
      "share_title": "好文标题",
      "share_desc": "摘要文字",
      "share_url": "https://mp.weixin.qq.com/s?__biz=abc&mid=1",
      "is_top": false,
      "private": false,
      "media": [],
      "location": null
    }
  ]
}
```

### `wx_favorites`：实时收藏夹

读实时 `favorite.db` 的 `fav_db_item`，按 `update_time DESC, local_id DESC` 排序。若 `contact.db` 暂时无法读取，会降级为
`contacts_available=false`（发送人显示名退回 wxid），而不是让整个收藏查询失败；但 `fav_db_item` 自身缺少必需列
`local_id`/`type`/`update_time`/`content` 会报 `schema_invalid`。

| 参数 | 类型 | 必填 | 默认值 / 约束 | 说明 |
|---|---|---|---|---|
| `query` | string | 否 | 默认 `""` | 标题/描述/标签/URL/来源/发送人/会话子串匹配 |
| `type` | string 或 integer | 否 | 可选 | 类型名 `text`/`image`/`voice`/`video`/`link`/`location`/`music`/`file`/`chat_log`/`app_msg`/`chat_record`/`note`/`miniprogram` 或整数；空字符串视为未传，无法识别的字符串报参数错 |
| `tag` | string | 否 | 可选 | 标签子串过滤 |
| `after_time` | integer 或 string | 否 | 可选 | `update_time` 下界（包含），Unix 秒或日期字符串 |
| `before_time` | integer 或 string | 否 | 可选 | `update_time` 上界（包含）；不能早于 `after_time` |
| `days` | integer | 否 | `>=1` | 最近 N 天，与 `after_time` 取更近下界 |
| `limit` | integer | 否 | 默认 `20`，`1..=500` | 本页条数 |
| `offset` | integer | 否 | 默认 `0`，`>=0` | 翻页偏移 |

返回含 `"ok": true, "read_only": true, "source": "readonly_snapshot"`、`favorites` 与 `total/returned/limit/offset/has_more`、
`contacts_available`（布尔）。CDN `datakey`/`thumbkey` 与原始 XML 不外传，签名参数去除；严格 XML 下截断/错配或
BOM/非冒号乱前缀 XML 标 `parse_error=true`，不把原始 XML 泄进 `description`/`text`。示例：

```json
{
  "ok": true,
  "read_only": true,
  "source": "readonly_snapshot",
  "contacts_available": true,
  "total": 1,
  "returned": 1,
  "limit": 20,
  "offset": 0,
  "has_more": false,
  "favorites": [
    {
      "local_id": 1,
      "item_type": 1,
      "type_name": "text",
      "update_time": 1700000500,
      "title": "",
      "description": "收藏正文",
      "url": "",
      "tags": ["worktag"],
      "from_user": "wxid_demo1",
      "from_name": "老张",
      "parse_error": false
    }
  ]
}
```

### `wx_group_members`：实时群成员列表

实时只读指定群的成员目录（不刷新在线成员、不注入）。成员 `username` 只按 `contact.id = member_id` 关联；找不到 wxid 的成员
保留 `member_id` 且 `username` 为空，计入 `unresolved_count`。

| 参数 | 类型 | 必填 | 默认值 / 约束 | 说明 |
|---|---|---|---|---|
| `group` | string | 是 | 非空字符串 | 群 wxid（`xxx@chatroom`）或唯一精确群名/备注（`contact.nick_name`/`contact.remark`） |
| `limit` | integer | 否 | 默认 `100`，`1..=1000` | 本页最多返回几名成员 |
| `offset` | integer | 否 | 默认 `0`，`>=0` | 翻页偏移 |

找不到群返回 `group_not_found`（`isError=true` content）；群名/备注精确匹配命中多个不同群返回 `bad_params`（歧义，请改用群 wxid）。
返回 `group`（解析出的真实群 wxid）与 `owner/total/unresolved_count/returned/limit/offset/has_more/members` 及 `ok=true/read_only=true/source="readonly_snapshot"`；
`members` 每项含 `member_id`、`username`、`group_nick`、`nick_name`、`remark`、`alias`、`display_name`（优先级：`备注 > 群昵称 > 昵称 > alias > wxid > member_id`）、`is_owner`。示例：

```json
{
  "ok": true,
  "read_only": true,
  "source": "readonly_snapshot",
  "group": "12345678@chatroom",
  "owner": "wxid_demo1",
  "total": 1,
  "unresolved_count": 0,
  "returned": 1,
  "limit": 100,
  "offset": 0,
  "has_more": false,
  "members": [
    {
      "member_id": 1,
      "username": "wxid_demo1",
      "group_nick": "老张-研发",
      "nick_name": "Alice",
      "remark": "老张",
      "alias": "ali1",
      "display_name": "老张",
      "is_owner": true
    }
  ]
}
```

## 自动回复：`live` 的坑

`wx_bot_start` 的 `live` **不传就是显式 false（dry-run）**，MCP 会把这个
`false` 明确发给 engine，而不是省略参数。

为什么不能省略：engine 侧的 `bot_set` 把「省略 live」解释成**保持当前设置**，
而 engine 自己记着上一轮的 `bot_live`。省略的话，用户「不带参数调一次
wx_bot_start」就会继承上一轮模式 —— 上一轮 live 过，这次就真的发消息了。
没有报错、没有日志，只有对方莫名其妙收到一条消息。

有测试守着：`bot_start_defaults_to_dry_run_explicitly`。

`wx_bot_stop` 反过来**不带 live**：停 bot 不该顺手改 live 开关，
否则下次启动的模式取决于「上次停之前是什么」，用户没法预期。

## 配置读写：为什么敢让 AI 直接改

`wx_config_set` 的落盘条件是 **TOML 解析通过**。校验失败时 engine 直接返回
`bad_params`，磁盘上的旧文件原样保留 —— 所以「边改边试」是安全的。

`save=false` 只校验不保存，用来在不改文件的前提下预览问题。

保存成功时会先把旧文件备份成 `bot-config.toml.bak-<时间戳>`，再立即热重载并
返回 `changes`（例：`["targets: 1 项 -> 2 项"]`）。

有测试守着：`config_set_description_promises_no_write_on_invalid`。

### 为什么 `wx_status` 在本地

它只调 `CreateToolhelp32Snapshot` 读进程信息，不碰数据库、不注入。
本地做省一次管道往返，而且 **engine 没跑时也能回答**
「微信在不在、DLL 在不在」—— 恰恰是 engine 起不来时最需要的信息。

### 为什么没有「直连 core」的实时降级模式

设计过，否决了。原因：

1. GUI 或 bot 可能正在跑，MCP 再注入一份就成了三份注入
2. 「engine 没跑」这个状态本身就该被暴露出来让用户去启动它，
   而不是让 MCP 偷偷绕过

所以 engine 没跑时，实时数据类工具会明确返回（`wx_bot_status`/`wx_bot_drafts`/`wx_bot_approve`/`wx_bot_reject` **先连 engine**，仅当 engine 不可达（`unreachable`，连接未建立）时才回退独立 `wxlink-bot` 专用控制管道，两者都不可达才失败）：

```json
{ "ok": false, "code": "engine_unavailable", "message": "engine 没在运行: ..." }
```

补充边界：上述 `engine_unavailable` 对应“连接未建立/管道不存在”。若 MCP 已缓存的 engine 长连接在 engine 退出后第一次复用失败，底层返回 `code="internal"`、`message` 以 `通信失败` 开头的传输错误并丢弃该连接，下一次调用重新连接管道即回到 `engine_unavailable`；这与只读/写操作都禁止在发送后盲目重发以杜绝重复执行的策略一致。

**为什么「只在连接未建立时回退」**：若已经连上 engine 发出了 `bot_approve`（真实发送写操作），随后响应超时或业务拒绝，**绝不**为了「找个能跑通的」切换到独立 bot 再发一次——那会造成重复发送。回退只发生在 TCP/管道连接根本没建立、一个字节都没发出去的场景，保证同一条指令只由一个进程执行一次。

这只约束**实时数据**。`wx_catalog_*` 与 `wx_vault_*` 读的是已经落盘的 SQLite，不调用 core 的
实时服务、不加载 payload、不注入，也提供不了实时降级；两种数据源在工具名和文档里分开。

## `wx_status` 里附带 bot 状态

engine 在跑时，`wx_status` 会额外发一次 `bot_status`，把结果放进 `bot` 字段 ——
AI 调一次就知道「自动回复开没开、是不是在真发」，不用再多调一个工具。

拿不到时是 `bot: null` + `bot_error: "原因"`，**不会**让整个 `wx_status` 变成
`isError`。理由：engine 在跑但正忙着一次 1.3 秒的注入，或者刚崩掉管道还没回收，
都是正常状态；「微信在不在、DLL 在不在」这些基础诊断信息不该跟着一起失败。

## 发送白名单的变更（重要）

**旧版**：`wx_send` 要求调用方传 `allow` 数组。

问题是那等于让 AI 客户端自己声明「我可以发给谁」—— 完全没有约束力。

**现在**：白名单**只能**来自 engine 的配置文件。`wx_send` 的参数只有
`target` / `text` / `dry_run`，AI 客户端无法绕过。

有测试守着：`send_does_not_accept_caller_supplied_allow`。

## 推送：订阅 engine 事件（v4）

**MCP 不再自己跑监视线程。**

旧版 `wx_watch_start` 用 `spawn_watch` 开一个自己的监视线程。问题是：

- GUI 也开着的话，engine 里有**一个**监视线程
- MCP 里又有**一个**
- 两边同时轮询 579 张表，注入次数翻倍，同一消息被处理两次

现在 MCP 只是 engine 的**事件订阅者**，而且用的是**本实例专属具名订阅**（`subscriber = "mcp:<pid>-<毫秒时间戳>"`，存在 instance 内存里）：

```text
wx_watch_start
  -> 向 engine 发 watch_set {running:true, targets:[...], subscriber:"mcp:<pid>-<ms>"}
  -> 起一个订阅线程，挂住一条连接，携带 subscriber 读事件
  -> 收到 event:message 先按本实例订阅的 allowed_tables 本地过滤，再转成 notifications/message
  -> 连接断了自动重连并重发同 subscriber 的 watch_set（重连 upsert 会更新属主为新连接 id）
wx_watch_stop
  -> 向 engine 发 watch_set {running:false, subscriber:"mcp:<pid>-<ms>"} 只撤销本实例订阅，不碰 legacy 与 bot 订阅
```

engine 内部由 `WatchHub`（订阅中心）统一管理：底层仍然只有**一个**只读监控线程，盯的是所有订阅 `targets` 的并集（bot 的订阅名是内部保留的 `"bot"`，GUI/CLI 旧式不带 `subscriber` 的 `watch_set` 归到 `"legacy"`）。因此：

- MCP 改推送目标或停止推送**不会**停掉 bot 的消息输入，也不会把 bot 或另一个 MCP 实例的订阅顶掉；
- `watch_status.targets` 是所有订阅目标的并集，`watch_status.subscriptions` 分别列出每个具名订阅；bot 是否被实际监控覆盖看 `bot_status.source`；
- 推送去重状态按实例命名空间落盘 `<data_root>/data/wxlink-push-seen.json`（最多保留 8 个命名空间）：同一个 `MCP` 重启会从自己的命名空间恢复已见消息不重复重推，而**同机器两个 MCP 实例互不吞对方消息**；旧版 `%TEMP%` 单文件只做只读兼容不再写入。

`wx_watch_status` 返回 `"mode": "engine-subscriber"`，能一眼看出走的是哪条路径。

### 为什么用独立连接

请求是一次性的（连上、发一个、收一个、断开），
事件订阅是长期的（挂住不动）。两者生命周期完全不同，
混在一条连接里只会让状态机复杂化。

### 断线重连

engine 可能重启（用户关掉重开、崩溃后 GUI 拉起新的）。
不重连的话监控会**静默失效**，而 AI 客户端完全不知道。

重连后第一件事是用同一个 `subscriber` 重发 `watch_set`——engine 重启后原订阅表已随进程清空，
重发同名 upsert 会把该订阅的属主 `owner_client` 更新到新连接，之后连接断开时也只清理当前属主仍是该连接 id 的订阅。

## `wx_watch` 已移除

旧的阻塞式 `wx_watch` 会占住连接直到窗口结束。engine 没有对应的 op。

现在调它会明确报错并指向替代方案：

```json
{ "code": -32602, "message": "wx_watch 已移除（它会阻塞住整个连接）。请用 wx_watch_start 启动后台推送" }
```

**不会**静默转发成别的 op —— 那会让调用方以为拿到了数据。

## 启动

```powershell
# 1. 先起 engine（实时工具依赖它；只用 wx_catalog_* / wx_vault_* 时可跳过）
cd target\release
.\wxlink-engine.exe

# 2. MCP 由 AI 客户端拉起（或手工测试）
.\wxlink-mcp.exe
```

手工测试：

```powershell
$req = '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"wx_status","arguments":{}}}'
$req | .\wxlink-mcp.exe
```

### 验证 bot 控制 / 配置读写（实测记录）

MCP 转发的结果形状必须和 `wxlink-ctl` 一致 —— 两个客户端走的是同一个
`dispatch`，形状不一致就说明协议层写错了。

```powershell
# 1) engine 侧真实状态（对照组）
.\target\release\wxlink-ctl.exe bot_status

# 2) MCP 侧同一份数据
@(
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}',
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"wx_bot_status","arguments":{}}}'
) | Set-Content req.jsonl -Encoding UTF8
Get-Content req.jsonl | .\target\debug\wxlink-mcp.exe
```

实测（2026-11-10）：MCP 的 `wx_bot_status` 和 `wxlink-ctl bot_status`
返回同样的字段（当时为 `running/live/received/sent/skipped/failed`，后续新增
`dry_runs/drafted/drafts_pending/draft_mode` 等，MCP 直接透传 engine 的 JSON）；
`wx_config_get` 和 `wxlink-ctl config_get` 返回同样的
`ok/path/text/valid/problems/targets/allow/llm`。

`wx_config_set` 的两条硬约束都实测过：

| 场景 | 实测结果 |
|---|---|
| 传非法 TOML | 返回 `isError=true` + `bad_params`；`bot-config.toml` 的 SHA256 **不变**，也没生成 `.bak` |
| `save=false` + 合法 TOML | 返回 `{ok, saved:false, valid:true, targets, allow}`；文件不变 |
| `save=true` + 合法 TOML | 返回 `{ok, saved:true, changes:[...]}`；生成 `bot-config.toml.bak-<时间戳>` 备份 |

## 踩过的坑：stdin 关闭时丢请求

MCP 是 `for line in stdin` 循环读请求，读完就该退出。

但 worker 线程可能还有排队的请求没处理完。第一版主线程读完 stdin
**立刻退出**，整个进程结束 —— worker 还在处理第二个请求，输出永远发不出去。

用 `Get-Content req.txt | wxlink-mcp.exe` 一次性喂三个请求，只回了第一个。

真实场景也会遇到：脚本化客户端发完最后一句话立刻关 stdin。
丢的是最后一个工具调用，表现是「AI 说它调了工具，但什么都没发生」。

**修法**：入队前 +1 的排队/在途请求计数（RAII guard，worker 处理并写出响应后才减一）+ 退出前等它清零（每 20ms 检查，上限 15 秒；到点只在 worker 已结束时才 join，不做无界 join）。另外 `ping`、`tools/list`、`logging/setLevel` 与轻量通知由主线程快路径直接处理，长工具执行期间不会饿死这些控制面请求。

为什么不用固定 sleep：快请求白等，慢请求（`sessions` 缓存未命中 2.3 秒）
还是会被砍掉。必须精确判断。
