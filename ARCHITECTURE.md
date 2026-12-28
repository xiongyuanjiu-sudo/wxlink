# WxLink 顶层架构

> 这份文档说明**为什么会有这么多进程**，以及它们各自的边界。
> 具体某个进程怎么用，看对应的专题文档。

## 一句话

**写操作集中由一个持锁的注入方完成，其余进程是客户端；默认读取根本不注入。**

上面的“一个注入方”约束的是发送、写入与需要 payload 的操作，不是说所有功能都要先启动
engine。下图重点是 engine 的服务与写入路径；默认读消息/会话/监控走另一条零注入快照路径，
不在图里画成注入箭头。不能把写入收敛的规则反过来理解成“读也必须注入”。

## 代码分层（23 个 crate，依赖只能向下）

`wxlink-core` 是整合在线能力的上层门面，不是所有库的底座。2026-12-24 把消息表命名
下沉到 `wxlink-message`，把图片解密/本地媒体索引下沉到新库 `wxlink-media`，离线归档库
不再依赖 core。桌面端因此也不在依赖闭包里，见 [ADR 0002](docs/decisions/0002-media-message-boundary.md)。
随后又把只读 SQL 校验和 WAL 压力探测下沉到零内部依赖的 `wxlink-sqlite-guard`，
注入侧的就近闸门直接依赖这条安全护栏，不再借 core 取规则，见 [ADR 0003](docs/decisions/0003-sqlite-guard-boundary.md)。
M20 的离线附件预览与只读静态站点仍留在 `wxlink-catalog` 的 `assets` / `site` 模块：
直接复用 `wxlink-media` 解密和 `wxlink-formats` 的自包含 HTML 阅读器。
M21 把 `catalog` 的纯文件 CLI 命令（`wxlink-cli/src/catalog.rs`）和 `dbbackup` 的纯文件子命令
（`dbbackup_repo.rs` 共用 `wxlink-vault::repository`）移出 `host` 专属模块，完整版与纯离线 CLI
共用一份实现；GUI 通过新增内部依赖 `vault` 直接复用媒体文件保全与备份 `prune`（纯文件层，不读进程），
离线桌面端与离线 CLI 的实际依赖树门禁同步纳入 `vault`，仍不含 `core` / `payload` / `inject`。
随后把进程内探针原语（`data`、`ipc`、`profile`、`seh`、`send` 与 `seh.c` 编译）抽成独立 `wxlink-probe`，
基础错误 `WxError` 放在 `wxlink-common`，`wxlink-core` 以 `pub use` 原路径转发；`wxlink-payload` 只依赖
`probe` 与 `sqlite-guard`，在 `--workspace` / `--all-features` 下也不会因特性合并链接 `rusqlite`、
`image` 或 `wxlink-ai`。`wxlink-mcp` 拆出默认 `live` 与 `--no-default-features` 纯离线构建：纯离线只编译
11 个本地工具（离线 `wx_status` + `wx_access_status` + 4 个 `wx_catalog_*` + 5 个 `wx_vault_*`）与公共 stdout 写出层，不含
`core`、`uia` 或 engine 连接/推送订阅模块。扩展库（朋友圈、收藏、通讯录/好友、群成员）的 `&rusqlite::Connection`
级解析与脱敏统一放在 `wxlink-vault`，离线 `Vault` 与 engine 零注入快照复用同一份代码：engine 仅在 `host`
特性下可选依赖 `wxlink-vault`，经 `core` 的 `Service::with_snapshot_dbs` 钉住明文快照连接调用，离线 engine
特性树不包含它；`wxlink-vault` 本身也不反向依赖 `core`。
默认运行目录在 M21 起统一为标准/便携运行根（`%LOCALAPPDATA%\WxLink` 或 exe 旁 `portable.flag` 对应的 `runtime`），
与程序安装目录（默认 `%LOCALAPPDATA%\Programs\WxLink`）分离；纯离线 GUI（`--no-default-features`）或
完整版 GUI 加 `--offline` 时不创建网络线程，不拉起或连接 engine。

| 层 | crate | 允许依赖的方向 |
|---|---|---|
| 基础值对象/工具 | `common`、`paths`、`message`、`sqlite-guard`、`uia` | 无内部依赖；`common` 另承载基础 `WxError`，`message` 只带 md5 等纯计算依赖，`sqlite-guard` 只用标准库 |
| 可独立复用的离线能力 | `state`、`ai`、`formats`、`media`、`vault`、`archive`、`probe` | 只向基础层；`state→paths`、`ai→common`、`formats→message`、`media→common,message`、`vault→common,message`、`archive→common,formats,message,paths`、`probe→common,sqlite-guard` |
| 契约与离线编排 | `ipc`、`assistant`、`catalog` | `ipc→common,paths`；`assistant→ai,common,message,paths,state`；`catalog→archive,common,formats,media,message`，**不依赖 core** |
| 产品整合/入口 | `core`、`gui`、`mcp`、`cli` | `core` 另依赖 `probe` 并原路径转发其模块；`mcp` 的 `live` 含 `core/uia`，`--no-default-features` 只含 `catalog,vault,message,ipc,paths`（加本地传递依赖 `archive/common/formats/media`）；CLI 按功能组合下层离线库，只有在线命令用 core |
| 宿主/注入适配 | `payload`、`inject`、`bot`、`engine` | `payload→probe,sqlite-guard`（不含 core/rusqlite/ai/image）、`inject→ipc`；`bot` 在非 `host` 特性下只依赖 `assistant,ai,message`（离线闭包不含 `core/ipc`），`host` 下加上 `core,ipc` 适配器供 engine 或独立 exe 用；`engine` 整合 `core,bot,assistant,ai,message,ipc`（仅 `host` 特性另含 `vault` 只读解析与 `paths` 访问策略判定）是外围宿主，不能被下层反向引用 |

消息 ID 判定在 `wxlink-message` 分两个明确函数（`gui` 因此直接依赖纯零内部依赖的 `message`）：
`is_wechat_username` 只判真实路由用户名（供发送/会话解析，不含 `"id="` 占位行号），`is_opaque_id_label` 判显示名是否为机器 ID（含 `id=`、`@openim` 且 trim，供上下文与 GUI 过滤昵称）。同名 `looks_like_wxid` 路由包装保留委托前者。

> `bot` 里的核心自动回复执行器 `BotSupervisor`（`supervisor.rs`）、模型热替换包装（`model_exec.rs`）都不引用 `core`/`ipc`/`serde_json`，
> 因此 engine（在线）、离线回放测试和独立 `wxlink-bot.exe` 用的是**同一个**决策/并发/取消/停机执行器，不再维护两套宿主算法。
> 宿主差异只在外围胶水：engine 把真发通过 `ReplyPort` 通道交回主线程走 `execute_send`，独立 bot 在主线程直接调本地带护栏的发送函数。

`scripts/architecture.ps1` 维护每个 crate 的直接依赖白名单，并单独读取离线 CLI、离线 Bot、
离线 Engine、离线桌面端、注入体精简树与纯离线 MCP 的实际依赖树（并额外断言注入体树不含
`rusqlite`/`libsqlite3-sys`/`image`/`zstd`/`wxlink-ai` 等宿主重型包），`ci.ps1` 同步跑纯离线 MCP 的
Clippy 与测试。GUI 的闭包里没有 `wxlink-core`、`wxlink-payload`
或 `wxlink-inject`；新增反向依赖会让本地 CI 在格式检查前失败。少数 crate 的
`wxlink-formats[dev]` 只用于合成快照测试，不算生产依赖。

## 交互式访问控制层

`wxlink-paths::access`（只依赖 `paths` 原有的路径解析与 `common` 私有 ACL 工具）存放一份独立的策略模型 `access-policy.toml`、统一判定函数（`evaluate_loaded` / `evaluate_config_save`）、CAS 原子保存（`save_policy`）与摘要审计（`record_access_audit`）。CLI、MCP（含纯离线）、GUI（含纯离线）和 `engine`（仅 `host` feature 可选依赖 `wxlink-paths`）共用这一份实现，不反向依赖任何宿主 crate，也不进入 payload 依赖树。

来源主体按请求参数里的协作式标记 `client_origin`（`cli`/`mcp`/`gui`，缺省 `other`）区分；CLI 直连本地命令、MCP 本地工具、`engine` 的 `dispatch_from` 与 `dispatch_read_only` 各自在真正执行处调用同一判定。策略独立于 `bot-config.toml` 存放，配合 `change_policy`（默认仅 `cli`/`gui` 开启）阻止 AI 借 `wx_config_set` 放宽 `allow` 或自改策略。bot 内部自动回复不经过该交互式门禁。详见 [访问控制](docs/ACCESS-CONTROL.md)。

## 进程图

```text
┌────────────┐   ┌────────────────────┐   ┌────────────┐
│ wxlink-gui │   │ wxlink-cli / 草稿命令│   │ wxlink-mcp │
│ 桌面界面    │   │（草稿走 call_bot_op）│   │ AI 入口     │
└─────┬──────┘   └─────────┬──────────┘   └─────┬──────┘
      │                    │  engine 优先        │ 命名管道（具名订阅）
      │ 命名管道           ▼                    ▼
      │          ┌──────────────────────────────────────────┐
      ├─────────▶│              wxlink-engine               │
      │          │  主线程：Engine / WatchHub / execute_send  │◀─┐
      │          │  单监视线程（只读快照，按订阅并集盯表）      │  │（engine 不可达且连接未建立时，
      │          │  常驻 BotSupervisor：监督线程+≤8模型worker│  │  CLI/MCP 的 bot_status/drafts/
      │          │  统一真发 execute_send + 草稿审批          │  │  approve/reject 回退到右侧控制管道）
      │          └─────────────────┬────────────────────────┘  │
      │                            │ 跨进程互斥租约 BotRunnerLease（互斥，不会同时双跑）
      │                            ▼                           │
      │          ┌──────────────────────────────────────────┐  │
      └──────────┤  wxlink-bot（独立模式，可选）              ├──┘ 命名管道 \\.\pipe\wxlink-ctrl-<hash>-bot
                 │  同一份 BotSupervisor + 精简控制端点（5 Op）│
                 │  真发直连 core（同样查白名单/护栏/限流）     │
                 └─────────────────┬────────────────────────┘
                                   ▼
                     注入（INJECT_LOCK 串行，core 限流）
                                   ▼
                 Weixin.exe 里的 wxlink_payload.dll
```

## 每个程序为什么存在

| 程序 | 存在理由 | 什么时候用 |
|---|---|---|
| `wxlink-payload.dll` | 注入微信，提供解密连接和发送能力 | 自动 |
| `wxlink-engine` | **唯一的注入发起方**；常驻，管理监视和自动回复 | 跑 GUI 时自动拉起 |
| `wxlink-gui` | 人的主界面 | 日常用 |
| `wxlink-mcp` | AI 客户端的入口（MCP 协议层） | 接 Claude/Cursor 等 |
| `wxlink-cli` | 一次性命令行操作、排查、脚本 | 调试和自动化 |
| `wxlink-bot` | 精简版自动回复（不需要 GUI/engine） | 只跑 bot 的机器 |

## 默认读取、写入与实验路线分开看

| 路线 | 用不用注入 | 谁是入口 | 证据与边界 |
|---|---|---|---|
| 默认实时读取：消息、会话、搜索、通讯录/好友/朋友圈/收藏/群成员、监控、MCP 实时查询 | **不用**；临时解密只读快照，不加载 payload、不需要 RVA | engine 收到 GUI/MCP 转发时由 engine 读；CLI/bot 独立运行时各自直接调 core 读（扩展库实时 MCP 工具固定用 engine 的 `snapshot_read`） | [实时只读链路](docs/READONLY.md)。快照仍需读取微信密钥，不是“不碰微信”，但无注入模块 |
| 发送等写入 | 需要 payload，受版本护栏、白名单、限流、审批约束 | GUI/MCP 转发给 engine；CLI/bot 独立调用时按 core 的注入锁串行 | [engine](docs/ENGINE.md)、[发送限流](docs/RATE-LIMIT.md)；常驻只改复用方式和空闲卸载 |
| 外部 UIA＋窗口消息备用路线 | 不注入，但写草稿/发送会让微信自己抢前台；MCP 写工具默认关闭并走 `[mcp].enable_uia_write` + `allow`/限流/审计，CLI `wxlink uia send` 不经过 engine 白名单/限流 | `wxlink uia` 或 MCP `wx_uia_*` | [UIA 路线](docs/UIA.md)；这是备用，不是默认发送路线 |
| 常驻 payload 读取实验 | 会注入，常驻开启期间代码留在微信里（2026-12-24 起不空闲自动卸载，显式关闭/退出才卸载） | 仅显式 `--resident-payload` 或 engine 启动环境开关 | [实验记录](docs/RESIDENT-READ-EXPERIMENT.md)：默认关闭、不推荐；M19 短时真机验证正常路径、单实例复用、自动卸载/冷重注与显式退出，忙库/SEH恢复分支仍只有合成证据 |
| 反射加载注入（同一条写入链路，只换加载方式） | 会注入，但手工映射不经过加载器、PEB 模块表里没有 payload 记录 | 宿主环境变量 `WXLINK_INJECT_MODE=reflective`；`inject.exe --reflective` | [反射加载注入](docs/REFLECTIVE-INJECTION.md)：默认关闭；TLS 伪造、共享机器码卸载、反射存活标记；仅在非微信测试进程验证，未在真实微信启用 |

## 为什么注入必须收敛到一个进程

实测一次注入 **150~1300 毫秒**，Host 侧有全局 `INJECT_LOCK`，
同一时刻只允许一个注入在飞。

如果每个程序各自注入：

| 问题 | 后果 |
|---|---|
| 注入次数 ×N | 每次都要重新 LoadLibrary 一个 DLL 副本 |
| 各自维护会话缓存 | 界面上的数据互相矛盾 |
| **各自跑监视线程** | **同一条消息被回复多次** |

第三条是致命的，前两条只是浪费。这里约束的是写入和消息监控协调；默认只读快照可以独立运行，
不需要为了“读一条消息”启动注入方。

**谁来防 bot 双跑**：engine 里的 bot 和独立 `wxlink-bot.exe` 都可能在「不开 GUI」与「开 GUI」之间切换先后启动，
单靠 engine 管道名防不了「两个 bot 同时回复同一条消息」。因此 bot 运行互斥单独用一把 **Windows 命名互斥锁**
（`core::bot_lease::BotRunnerLease`，`CreateMutexW` + `WaitForSingleObject(0)` + `Drop` 时 `ReleaseMutex` 且带 `PhantomData<Rc<()>>`
保证只在获取锁的线程释放；进程崩溃由操作系统标 `WAIT_ABANDONED` 自动接管）配合持有者诊断 JSON：
- 后启动的一方抢不到锁：engine `bot_set(running:true)` 返回明确错误码 `bot_runner_busy`（engine 本体继续服务 GUI）；独立 `wxlink-bot` 打印占用者信息退出；
- **租约只在获取它的主线程持有和释放**；释放顺序是「先停监督器/运行循环并取消模型任务 → 等在飞投递收尾 → 再释放租约」。
- 跨进程安全还体现在草稿审批上：草稿队列读写用 `bot-drafts.json.lock` 文件锁事务 + 临时文件原子 rename，`bot_approve` 先把草稿持久化认领为 `approving` 再发送，两个进程同时点批准也只有一个能认领成功。

**监控订阅归属**：engine 里只有一个只读监视线程，由 `WatchHub` 维护多个逻辑订阅（内部 `"bot"`、兼容缺省 `"legacy"`、外部具名如 `"mcp:<pid>-<ms>"`）。底层目标为各订阅 `targets` 并集；bot 只消费属于 `"bot"` 订阅目标的消息，MCP 推送断开只清理当前属主仍是该连接的具名订阅，互不影响。

## 协议层为什么独立成 crate

`wxlink-ipc` 只有 serde + windows 依赖，**不依赖 wxlink-core**。

这样 GUI 编一个界面不需要先把整个 core（含 aes/hmac/rusqlite/zstd）
编一遍。而 engine ↔ gui 的契约（`docs/GUI-PROTOCOL.md`）也能被
独立测试。

## 哪些能力是「本地」的

不是所有操作都要经过 engine。以下这些在调用方本地做：

| 能力 | 在哪 | 为什么 |
|---|---|---|
| 列微信进程 | 各自本地 | 只读 `CreateToolhelp32Snapshot`，不注入，几毫秒 |
| 读配置文件 | 各自本地 | 一次文件读，纳秒级 |
| MCP 推送 | MCP 本地 | 是 MCP 自己的机制，engine 不关心 |
| `wx_status` | MCP 本地 | engine 没跑时也要能回答（那正是最需要诊断的时候） |

## 共享状态

| 状态 | 存在位置 | 谁写 |
|---|---|---|
| 会话缓存 | engine 内存 | engine 主线程 |
| 限流状态 | `%TEMP%\wxlink-ratelimit.json`（测试隔离临时根） | 任何发送方（文件锁） |
| 推送去重表 | 运行根 `data/wxlink-push-seen.json`（按实例 `subscriber` 分命名空间；旧 `%TEMP%` 文件只读兼容） | MCP（保留其它实例命名空间，最多 8 个） |
| 表清单缓存 | `%TEMP%\wxlink-tables.json` | 任何需要的人 |
| 配置 | `bot-config.toml`（标准运行根在 `config/` 子目录；原子临时文件 + rename 写盘，`.bak` 毫秒备份，支持 `base_rev` 乐观并发保护） | 人 / GUI / engine（API） |
| 限流配置 | `rate-limit.toml` | 人 |
| 心情与长期记忆 | 运行根 `data/bot-state.json`（实例化 `MoodStore`：私聊裸 wxid key 兼容旧文件，群用 `group:<room>` key 物理隔离） | bot 监督线程内串行写（重置时递增代数防止旧 judge 迟到结果覆盖新状态） |
| 待审批草稿队列 | 运行根 `data/bot-drafts.json` + 旁路事务锁 `bot-drafts.json.lock` | 宿主进程通过 `DraftStore` 锁内事务读写（`list_fresh` 直接读磁盘最新快照避免内存遮蔽） |
| bot 启停持久化 | 运行根 `data/wxlink-bot-runtime.json`（`{"enabled": bool, "live": bool}`，兼容旧只有 `live` 的文件） | engine `bot_set`（`enabled=false` 时重启不自动拉起） |
| bot 运行互斥锁 | Windows 命名互斥锁（带当前用户标签）+ 持有者 JSON 诊断文件 | 抢到锁的 bot 宿主主线程（RAII `!Send`） |

## 端口与命名

**不开任何 TCP 端口。** 进程间只走 Windows 命名管道：

```text
\\.\pipe\wxlink-ctrl-<用户SID哈希>          # engine 控制与事件管道
\\.\pipe\wxlink-ctrl-<用户SID哈希>-bot      # 独立 wxlink-bot 专用控制管道（由 bot_pipe_name() 派生）
```

带用户哈希是为了同一台机器上多个用户互不干扰；独立 bot 控制管道加 `-bot` 后缀是为了**绝不和 engine 管道同名**（设置 `WXLINK_TEST_PIPE` 测试时派生名同样跟着变，互不串台）。
GUI 永远不连 `-bot` 管道（只连 engine）；CLI `drafts` 与 MCP 的 `status/drafts/approve/reject` 通过 `call_bot_op` 先连 engine、仅在连接未建立时回退 `-bot`。
没有端口冲突、没有防火墙弹窗、默认只允许同用户连接。

## 相关文档

- [engine](docs/ENGINE.md) —— 常驻服务怎么跑
- [控制协议](docs/GUI-PROTOCOL.md) —— GUI ↔ engine 的数据契约
- [桌面端](docs/GUI.md) —— 为什么这么设计界面
- [MCP](docs/MCP.md) —— MCP 为什么变成纯客户端
- [会话发现](docs/SESSIONS.md) —— 为什么不能查 SessionTable
- [实时只读链路](docs/READONLY.md) —— 默认读取为什么不需要注入
- [项目当前状态](PROJECT-STATE.md) —— 已验证事实、未验证实验与当前运行限制
