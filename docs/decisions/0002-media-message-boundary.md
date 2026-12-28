# ADR 0002：消息命名与离线媒体下沉，切断离线库到 core 的反向依赖

- 状态：已采用（2026-12-24）
- 相关：[0001 离线数据层](0001-offline.md)、[0003 SQLite 护栏下沉](0003-sqlite-guard-boundary.md)、[顶层架构](../../ARCHITECTURE.md)、[解析档案库](../CATALOG.md)

## 背景

`wxlink-catalog` 定位为离线可用的解析档案库，桌面端的“数据与备份 / 聊天档案”也直接使用它。
但它曾为了三件纯离线的事依赖整个 `wxlink-core`：

1. 调 `parse_message`，实际实现早已在 `wxlink-message`，core 只是再导出；
2. 算消息表名 `table_of(wxid)`，原实现和测试却留在 core；
3. 用 `MediaIndex` / `MediaOutput` 在本地账号目录里定位、解密 `.dat`、复制附件。

这使离线 catalog 的依赖闭包包含 core，GUI 又依赖 catalog，于是桌面端间接编译并链接了
在线服务、微信进程访问和一堆本不属于离线界面的依赖。物理上分了 crate，逻辑上仍是从
上层离线库反向指向全功能 core。

同时 `scripts/architecture.ps1` 的白名单停留在新库加入前：catalog、vault、uia、media 等
变化没有同步，真实 CI 第一步会直接报“未登记模块”。只画依赖图、没有可执行门禁，分层
很快再次漂移。

## 决定

### 1. 消息相关规则归 `wxlink-message`

`table_of`、`is_msg_table`、`md5_of_table` 及其回归测试移到
`wxlink_message::session`，并把 session 模块公开。`wxlink-core::session` 与根导出只做
兼容转发，旧路径保持可用。`wxlink-message` 为此只新增纯计算的 `md5` 依赖，不引入
数据库、进程或运行目录。

目录库改为直接使用 `wxlink_message::parse::parse_message` 和
`wxlink_message::session::table_of`。

### 2. 新增 `wxlink-media`，只拥有离线本地媒体能力

新库包含 `.dat` V0/V1/V2 解密、图片魔数识别、V2 密钥缓冲区匹配、`MediaOutput` 和
`MediaIndex` 的本地扫描/索引/物化。它依赖 `wxlink-common`（共用文件名清洗）和
`wxlink-message`（解析结果类型），不依赖 core、rusqlite、windows 或进程访问。

`sanitize_filename` 的单一实现移到 `wxlink_common::text`；archive 与 core 的旧路径
保留再导出，避免离线导出与媒体物化生成不同文件名。

### 3. 在线能力留在 core 的适配包装

`wxlink_core::media` 保留公开路径与 `MediaIndex` 类型，内部包一层 `wxlink-media`。
需要只读 Service 的能力仍在这里：

- `hardlink.db` 的 `enrich_from_service` / `enrich_for_md5s`；
- 运行中微信只读内存的 V2 图片密钥探测；
- 从 `media_*.db` 的 `VoiceInfo` 提取 SILK；
- `find_account_dir` 从 core 句柄缓存推导账号根目录。

包装层保留原调用签名与返回语义：非语音消息直接委托本地索引；语音传给 core 包装时
仍区分 `db_voice_available` / `db_voice_offline` / `extracted_silk`，传给离线 `media`
时只报 `db_voice_offline`，不会偷偷访问 Service。V2 内存探测仍只在在线路径发生。

这不是“把 core 改名搬走”：纯离线实现现在真的没有 core 依赖，core 反过来依赖它。

### 4. 架构门禁描述真实图并检查离线闭包

`scripts/architecture.ps1` 白名单同步到 21 个 crate；catalog 的允许集合不含 core。
除逐 crate 直接依赖外，还读取实际 `cargo tree` 的离线 CLI、Bot、Engine、GUI 闭包。
GUI 检查明确要求只有离线/界面库，一旦 core、payload 或 inject 被传递引入就失败。
CI 原本已经调用该脚本，修复后重新成为有效防线。

## 没有选择

- **把 core 拆成几个新 crate 一次重写**：在线 Service、媒体增强、导出互相引用面大，
  一次性移动超出本次边界，回归风险不成比例。先切断最明确的离线→在线反向边。
- **在 catalog 复制一份媒体逻辑**：短期依赖图好看，长期两套 `.dat`/路径规则必然分叉，
  所以抽共享库而非复制。
- **让 catalog 依赖 core，仅文档写“离线可用”**：依赖图仍是反的，GUI 仍被迫编译 core；
  这不是分层。

## 验证与边界

- 纯离线媒体的 4 个解密/索引测试随实现迁到 `wxlink-media` 并通过；消息表名 2 个测试
  留在 `wxlink-message`；sanitize 的共同规则新增边界测试。全量测试与严格 Clippy 的最终
  数量见 [PROJECT-STATE](../../PROJECT-STATE.md) 当前快照。
- `cargo tree -p wxlink-gui --edges normal,build` 的 wxlink 闭包为
  archive、catalog、common、formats、gui、ipc、media、message、paths；不含 core/payload/inject。
- 本轮是源码依赖重组，不改外部命令、MCP 工具、控制协议、数据库格式或默认安全路线，
  没有构建/注入新 payload，也没有做真实微信测试。
