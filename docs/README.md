# WxLink 文档索引

- 使用已有数据：[离线归档](ARCHIVE.md) · [快速开始](../GETTING-STARTED.md)
- 参与开发：[环境与测试](engineering/development.md) · [架构决策：离线层](decisions/0001-offline.md) · [消息与媒体下沉](decisions/0002-media-message-boundary.md) · [SQLite 安全护栏下沉](decisions/0003-sqlite-guard-boundary.md)
- 维护项目：[当前状态](../PROJECT-STATE.md) · [发布条件](../ROADMAP.md) · [发布步骤](RELEASE.md)

## 开发与维护

- [开发环境与常用命令](engineering/development.md)
- [代码规模、依赖与构建基线](engineering/baseline.md)
- [运行文件分类与迁移边界](engineering/runtime-files.md) · [重构前的数据与测试盘点](engineering/inventory.md)

## 功能专题

| 文档 | 讲什么 | 关键结论 |
|---|---|---|
| [会话发现](SESSIONS.md) | 怎么知道"谁在找我" | `SessionTable` 会崩，改用 contact 反查 + message 时间戳；现在走不注入的只读快照 |
| [实时只读链路](READONLY.md) | 读消息、监控和 MCP 查询怎么摆脱 DLL 注入 | `Service` 的读操作走临时解密快照，只有发送走 payload；含新鲜度、清理与边界 |
| [常驻 payload 读取实验](RESIDENT-READ-EXPERIMENT.md) | 单次注入长期复用到底能不能读真实消息 | **显式实验、默认关闭；不推荐启用**。A/B 有速度优势，但15分钟soak仍偶发失败，后续重查询伴随微信崩溃；M19 短时真机验证正常路径、单实例复用、自动卸载/冷重注与退出，忙库/SEH恢复分支仍只过合成测试 |
| [MCP 推送](PUSH.md) | 客户端怎么实时收到消息 | 三线程架构 + `notifications/message`，不阻塞不轮询 |
| [MCP 服务器](MCP.md) | MCP 现在怎么工作 | 实时业务转发 engine（读走只读快照、写才注入）；`wx_catalog_*`/`wx_vault_*` 离线只读档案库；`wx_uia_*` 外部界面备用路线；工具总数以源码与测试为准 |
| [发送限流](RATE-LIMIT.md) | 怎么控制发送频率 | 三层限制 + 静音时段，**未配置则不限制** |
| [访问控制](ACCESS-CONTROL.md) | CLI / MCP / GUI / 管道客户端共用一套交互式权限策略 | 独立 `access-policy.toml`，默认 `enabled=false` 不影响原有用法；开启后按 4 主体 × 8 能力放行，AI 默认无 `change_policy` 防自我提权，bot 自动回复不走此表 |
| [自动回复 bot](BOT.md) | 怎么做一个自动回复守护进程 | **LLM** + 人设/心情/长期记忆、配置热加载、严格配置校验 |
| [个人归档](ARCHIVE.md) | 怎么离线翻旧记录、把归档加密带走 | 不注入不依赖微信：`.db/.json/.html` 跨来源检索；`.wxarc` 口令加密 + 分块认证，错密码/篡改/缺块都拒绝；Catalog 的只读静态站点属于独立消费路径 |
| [数据库备份](BACKUP.md) | 怎么把微信多库解密、附件保全、归档和定时增量备份 | `dbbackup run`：每库密钥→解密校验→内容寻址快照；`dbbackup media` 纯文件保全附件原字节到 `media/`；`dbbackup prune` 默认只读预览、确认 `--apply` 后加锁清理无引用旧对象；纯离线 CLI 支持纯文件子命令 |
| [解析档案库](CATALOG.md) | 怎么合并解析快照、控制附件、GUI 与 MCP 离线查看与发布 | 默认 `merge` 增量合并不删旧（`auto` 恒合并），显式 `--mode replace` 才重建；`server_id` 稳定键与真实新增/更新/未变计数；无主附件 `gc-attachments` 两步清理；纯离线 CLI 跑全部 `catalog`，纯离线 GUI 不连 engine |
| [离线扩展库](VAULT.md) | 备份解出的非聊天数据库怎么消费 | `wxlink-vault` + `wxlink vault` + MCP `wx_vault_*`：朋友圈（媒体元数据/ISAAC-64 本地解密）、收藏夹、通讯录/好友分类目录、群成员目录、离线撤回归档；其余库仍只备份未解析 |
| [外部 UIA 路线](UIA.md) | 不注入怎么读取可见界面、切会话、写草稿和备用发送 | `wxlink-uia` + `wxlink uia` + `wx_uia_*`：Raw View 读取、ValuePattern/PostMessage、发送三重确认；写入会让微信自己抢前台，MCP 写工具默认隐藏并过 `allow`/限流/审计，CLI `wxlink uia send` 不走 engine 白名单/限流 |
| [只读诊断](DIAGNOSTICS.md) | 怎么在不注入、不改配置的前提下找故障 | `wxlink doctor`：实时链路、目录（纯 PathPlan 与实际启动一致、绝不自动初始化）、备份仓库（含媒体 `vault.media`）、Catalog 与密钥缓存；报告默认不含消息正文 |
| [上下文管理](CONTEXT-WINDOW.md) | prompt 怎么组装、什么时候压缩 | **只按长度限制**（硬上限 15 万 token），超了阶梯压缩；每条带发言人 |
| [人设与心情](PERSONA.md) | 角色怎么有"活人感" | 2500 字活人版预设 + 七维情绪状态机，每轮回复后自动更新 |
| [桌面端](GUI.md) | 为什么要做 GUI、架构怎么分与纯离线模式 | 完整版 GUI 通过 engine 读写，默认读取不注入、写入集中治理；「数据浏览」页可视化查看通讯录/好友、朋友圈、收藏夹与群成员（实时零注入快照或本地备份仓库）；纯离线 GUI（`--no-default-features`）或 `--offline` 不建网络线程、不拉起/连接 engine、默认进档案/导入页 |
| [控制协议](GUI-PROTOCOL.md) | GUI 和 engine 之间怎么通信 | 命名管道 + 长度前缀 JSON，事件 id 恒为 0 |
| [engine](ENGINE.md) | 常驻服务怎么跑 | GUI/MCP 的共享服务，默认实时读取走零注入快照，写入才用 payload；含契约与端到端测试说明 |
| [常驻注入](RESIDENT-INJECTION-FEASIBILITY.md) | 单次注入改成持续生效值不值得 | **已实施**（2026-11-12）。前七节是当时的静态分析，**第八节起是实施记录**：实测数据、七个坑、验证清单；8.12/8.13 记录心跳修复、后续恢复策略与 M19 短时正常路径复验边界 |
| [反射加载注入](REFLECTIVE-INJECTION.md) | 注入怎么不留模块记录 | **显式 opt-in，默认关闭**：`WXLINK_INJECT_MODE=reflective` 时 `inject.exe --reflective` 手工映射 DLL（不经过 LoadLibrary、PEB 无模块记录）；含静态 TLS 伪造、镜像外共享机器码卸载、CRT detach 补调与反射存活标记；仅非微信测试进程验证，未在真实微信启用 |
| [试错记录](LESSONS.md) | 做错过什么、怎么发现的 | **27 个案例，按症状查索引**，正文在 `lessons/` 下（只读需要的那篇） |
| [发布与签名](RELEASE.md) | 怎么打可复现的正式发布包 | 固定工具链 + `--locked` + `/Brepro`/`/DEBUG:NONE`；先签名再用 `wxlink checksums` 出清单；含真实 Authenticode runbook |
| [占位符被当文字问题（已修复）](KNOWN-ISSUE-placeholder-text.md) | bot 回 `[图片 390.8KB]` 显示成一行字 | **已修复**：上下文改写 + 输出剥离两道防线均已落地并有测试 |
| [LLM 配额](LLM-QUOTA.md) | 防止账单失控 | **默认启用**，三重限制，状态落盘 |
| [上下文与档位](CONTEXT.md) | 这套文档怎么被加载、思考档位怎么设 | 先读项目约束和当前进度，按需查阅历史 |

## 项目级文档（在根目录）

| 文档 | 讲什么 |
|---|---|
| [AGENTS.md](../AGENTS.md) | **动手前必读**：安全红线、架构约束、验证门槛 |
| [PROJECT-STATE.md](../PROJECT-STATE.md) | **当前状态**：跑什么版本、bot 什么状态、最近改了什么、待办 |
| [README](../README.md) | 项目总览、当前能力、快速验证 |
| [快速开始](../GETTING-STARTED.md) | 从零跑起来 |
| [顶层架构](../ARCHITECTURE.md) | 为什么有多个进程、默认读取为什么不注入、写入如何收敛、哪些能力在本地完成 |
| [设计](../DESIGN.md) | 分层与模块职责 |
| [消息类型解析](../MESSAGE-PARSING.md) | `local_type` 复合值、zstd、群前缀；**文本消息也可能是压缩存储的** |
| [分库结构](../STORAGE.md) | 同一会话的消息分散在 4 个库 |
| [分库规则](../SHARDING.md) | 每库存约 365 天 |
| [发送者解析](../SENDER.md) | `real_sender_id` 是**每个分库自己**的 `Name2Id` rowid，不是全局编号 |
| [加密与密钥](../ENCRYPTION.md) | SQLCipher 4.1.0，零注入恢复每库密钥、离线解密与多库备份 |
| [RVA 适配](../RVA-ADAPTATION.md) | 升级微信后怎么重新定位函数 |

## 事故记录

- [2026-11-10 SQL 崩溃事故](incidents/2026-11-10-sql.md)：`SessionTable` 禁用原因与复盘。
- [2026-12-24 常驻读取重查询崩溃](incidents/2026-12-24-resident-read-stress-crash.md)：真实环境压力探针期间微信访问违例；实验后端不推荐启用。

## 建议阅读顺序

> 开始工作前阅读 [AGENTS.md](../AGENTS.md) 和 [PROJECT-STATE.md](../PROJECT-STATE.md)。

**第一次接触这个项目：**

```text
README -> GETTING-STARTED -> DESIGN -> docs/SESSIONS
```

**要改代码：**

```text
AGENTS.md（硬约束）-> PROJECT-STATE.md（现在什么状态）
-> DESIGN -> 目标功能对应的 docs/ 专题 -> 源码
```

**查「这里为什么这么写」：**

```text
docs/LESSONS.md（按症状查索引）-> 只读命中那一篇 lessons/*.md
```

**要适配新微信版本：**

```text
RVA-ADAPTATION -> wxlink scan / wxlink adapt
```

**要发布 / 签名：**

```text
docs/RELEASE -> ci.ps1 -> build.bat -> wxlink checksums -> signtool
```

**做自动回复：**

```text
docs/SESSIONS（谁找我）-> docs/PUSH（怎么知道）
-> docs/RATE-LIMIT（别太快）-> docs/BOT（组装 + LLM + 热加载）
```

**要用 MCP（AI 客户端）：**

```text
docs/MCP（架构 + 白名单变更）-> docs/ENGINE（它依赖的服务）
-> docs/PUSH（推送机制）
```

**要改桌面端 / 加界面：**

```text
docs/GUI（为什么这么设计）-> docs/GUI-PROTOCOL（数据契约）
-> docs/ENGINE（服务端怎么跑）-> crates/wxlink-gui
```

**要避免重复踩坑：**

```text
docs/LESSONS -- 27 个真实失败方向 + 怎么定位 + 正确做法
```

**要调 engine：**

```text
docs/ENGINE -> crates/wxlink-engine/src/main.rs（线程模型）
-> crates/wxlink-engine/src/engine.rs（状态）
调试：wxlink-ctl.exe ping / status / sessions
```

**接 LLM：**

```text
docs/BOT 的「接入 LLM」一节 —— 配置、--test-llm 验证、决策顺序
核心实现：crates/wxlink-ai/src/{http,llm}.rs
```
