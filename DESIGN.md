# wxlink —— 微信 MCP 服务器（纯 Rust）

> 目标：把已验证的微信能力重做成一个**单一 Rust workspace**，
> 对外暴露 MCP 协议，对内直连微信进程。

---

## 一、整体架构

```
┌──────────────────────────────────────────────────────────┐
│  MCP 客户端（Claude Desktop / Cursor / 任何 MCP host）      │
└────────────────────────┬─────────────────────────────────┘
                         │ stdio (JSON-RPC 2.0)
┌────────────────────────▼─────────────────────────────────┐
│  wxlink-mcp  ——  MCP 协议层（纯客户端，不注入）             │
│    rmcp + tokio                                          │
│    16 个工具：status / send / read / search / sessions /  │
│    watch_* / selftest_push / tables / backup /            │
│    bot_* / config_get / config_set / sql                  │
└────────────────────────┬─────────────────────────────────┘
                         │ 进程内函数调用
┌────────────────────────▼─────────────────────────────────┐
│  wxlink-core  ——  业务能力层                              │
│  ┌──────────────┬──────────────┬───────────────────────┐ │
│  │ wechat       │ data         │ profile               │ │
│  │ 进程发现     │ SQLite 读取   │ RVA 表 + 版本适配      │ │
│  │ 注入/卸载    │ 跨库合并      │ 签名校验               │ │
│  └──────────────┴──────────────┴───────────────────────┘ │
└────────────────────────┬─────────────────────────────────┘
                         │ CreateRemoteThread / 直接调用
┌────────────────────────▼─────────────────────────────────┐
│  wxlink-payload  ——  注入到 Weixin.exe 的 Rust DLL        │
│    发送 · 读库 · 监控                                     │
└──────────────────────────────────────────────────────────┘
```

---

## 二、为什么纯 Rust 能成立

在动手前我验证了三个前置条件：

| 条件 | 结论 | 依据 |
|---|---|---|
| 能编 DLL 并注入 | ✅ | `cdylib` + MSVC 工具链已装 |
| 能调 Win32 API | ✅ | `windows` crate |
| RVA 可集中管理 | ✅ | 实测同一常量在旧代码里抄了 5 份，正是要解决的问题 |

### 关键技术风险与对策

| 风险 | 对策 |
|---|---|
| DLL 里 panic 会拖垮微信 | `panic = "abort"` + 所有入口 `catch_unwind` 兜底 |
| std 在 DllMain 里不安全 | DllMain 只 `CreateThread`，所有逻辑在独立线程 |
| 分配器与宿主冲突 | 用系统分配器，不引入 jemalloc/mimalloc |
| SSL/SQLite 依赖冲突 | 不链接任何会被微信加载的库 |
| 崩溃无法排查 | 每个入口写 UTF-8 日志到 %TEMP% |

---

## 三、crate 结构（当前）

早期草稿只列了 core、payload、cli、mcp；后来按实际依赖逐步拆分到 23 个 crate（含进程内探针原语库 `wxlink-probe`）。现行分层以
[顶层架构](ARCHITECTURE.md) 和可执行的 `scripts/architecture.ps1` 为准，下面只列职责：

| 层 | crate | 职责 |
|---|---|---|
| 基础 | `wxlink-common`、`wxlink-paths`、`wxlink-message`、`wxlink-sqlite-guard`、`wxlink-uia` | 文本/时间/崩溃报告、标准与便携路径、消息类型/解析/表名、只读 SQL 校验与 WAL 写入压力闸门、纯外部界面读取 |
| 离线能力 | `wxlink-state`、`wxlink-ai`、`wxlink-formats`、`wxlink-media`、`wxlink-vault`、`wxlink-archive` | 共享状态、AI/HTTP、导出格式、图片解密与本地媒体索引、非聊天库与备份仓库纯文件层（媒体文件保全、prune、共享运行锁）、归档与备份 |
| 契约/编排 | `wxlink-ipc`、`wxlink-assistant`、`wxlink-catalog` | 命名管道与事件契约、上下文/人设/决策、离线解析档案库（含按需图片恢复与只读静态站点发布） |
| 产品整合 | `wxlink-core`、`wxlink-gui`、`wxlink-mcp`、`wxlink-cli` | core 整合在线业务并兼容旧路径；GUI/MCP/CLI 是入口，其中 GUI 不依赖 core |
| 宿主/注入 | `wxlink-payload`、`wxlink-inject`、`wxlink-bot`、`wxlink-engine` | 微信内 DLL、注入器、独立 bot 与常驻服务 |

两个关键方向：**常规读取不必进 payload/core**，离线格式、媒体、归档、catalog 可以独立
编译测试；**只有在线整合层和宿主适配器依赖 core**，core 不会成为离线工具链的底座。
消息表命名/媒体下沉和 SQLite 护栏下沉的决定见 [ADR 0002](docs/decisions/0002-media-message-boundary.md) 与 [ADR 0003](docs/decisions/0003-sqlite-guard-boundary.md)。

---

## 四、RVA 管理（核心设计）

### 问题

旧代码里同一常量抄 5 份：

```cpp
ilink_v7.cpp                 RVA_FACTORY_A = 0x709160;
06-send-v3-objectfactory.cpp RVA_FACTORY_A = 0x709160;
ilink_v6.cpp                 RVA_FACTORY_A = 0x709160;
...
```

### 新方案：profile 文件 + 编译期校验

```toml
# profiles/4.2.0.52.toml
[meta]
weixin_version = "4.2.0.52"
dll_size       = 204305968
dll_sha256     = "E0428A7B691853DE496532523C2C09AA095F90941C37C9F4CFB3F137F3C66556"

[rva]
send_message   = 0x19E5F00
dispatch_52f0  = 0x19E52F0
prep_5060      = 0x19E5060
factory_a      = 0x709160
build_param1   = 0x19B9D10
create_param2  = 0x000F910
copy_param2    = 0x005F2B0
wxmalloc       = 0x754BCDC

[vtable]
param1         = 0x92EA088
message_c      = 0x9026B48
block_c        = 0x9026AB8

[global]
dispatcher_root = 0xBB92FA0
sender_offset   = 0x310
```

启动时：

1. 读 `Weixin.dll` 实际大小 + SHA256
2. 在 `profiles/` 里找匹配项
3. 命中 → 用该 profile；未命中 → **明确报错并提示适配**，绝不瞎猜

这样适配新版本 = 加一个 toml 文件，代码一行不改。

---

## 五、MCP 工具定义

**已实现 16 个**（实际清单见 [README](README.md) 和 [MCP 服务器](docs/MCP.md)，
这里只列设计阶段定下的核心几个）：

| 工具 | 参数 | 作用 |
|---|---|---|
| `wx_status` | — | 进程/版本/profile 是否就绪 |
| `wx_send` | `target`, `text`, `allow[]` | 发消息（强制白名单） |
| `wx_read` | `target`, `limit`, `since` | 读历史（已解析） |
| `wx_search` | `keyword` | 找人 |
| `wx_sessions` | `limit` | 列出最近会话 |
| `wx_watch_start` | `targets[]` | 后台推送（非阻塞） |
| `wx_sql` | `query`, `db` | 只读 SQL（进阶） |

> `wx_watch`（阻塞式）在设计阶段存在，后来**移除了** —— 它会卡住整个连接。
> 调用会得到明确错误并指向 `wx_watch_start`。

### 安全闸门（沿用已验证的设计）

`wx_send` 必须显式给出 `allow` 白名单，空则拒绝。这条在 Python 版已实测 6 个用例，Rust 版照搬。

---

## 六、分期（全部完成）

| 期 | 内容 | 验收 | 状态 |
|---|---|---|---|
| **一期** | `wxlink-core` 的 data/parse/contact/session + `wxlink-mcp` 只读工具 | MCP 客户端能读到正确解析的微信消息 | ✅ |
| **二期** | `wxlink-payload`（Rust DLL）+ 注入器 + `wx_send` | 能发消息且微信不崩 | ✅ |
| **三期** | 监控、自动回复、打包分发 | 完整替代 Python 版 | ✅ |

**设计之外追加的**（原计划里没有）：

| 追加 | 原因 |
|---|---|
| `wxlink-engine` 常驻服务 | 多个进程各自注入会导致**同一条消息被回复多次**，注入必须收敛到一个进程 |
| `wxlink-gui` 桌面端 | 命令行不好用，且要能看到「为什么它没回我」的决策标签 |
| `wxlink-bot` 自动回复 | 需求从 MCP 客户端手工调用变成常驻服务 |
| LLM 人设 + 心情状态 | 规则回复太死板，见 [BOT.md](docs/BOT.md) 的「为什么删规则」 |

---

## 七、从旧代码搬什么

已实测验证、直接照搬（**不重新逆向**）：

| 能力 | 来源 | 状态 |
|---|---|---|
| 发送配方 | `work/13-active-send/src/ilink_v7.cpp` | ✅ 实测送达 |
| 读库方法 | `deliverable/src/03-db-reader.cpp` | ✅ 实测可用 |
| 监控 | `deliverable/src/02-monitor.cpp` | ✅ 延迟 <400ms |
| 消息解析 | `lib/wxtool/_parser.py` | ✅ 22 条全解对 |
| 跨库合并 | `lib/wxtool/_messages.py` | ✅ 三库合并正确 |
| 会话归属 | `lib/wxtool/_session.py` | ✅ 已验证 |
| 方向判定 | `lib/wxtool/_actor.py` | ✅ 已验证 |
| RVA 表 | 散落各处 | 汇总成 profile |

**关键：所有逆向结论都已确定，Rust 只做工程重写，不重复调研。**
