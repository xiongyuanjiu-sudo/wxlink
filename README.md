<div align="center">

# WxLink

**Windows 微信 4.x 桌面工具箱 · 纯 Rust 实现**

[![Rust](https://img.shields.io/badge/Rust-2021-orange?logo=rust)](rust-toolchain.toml)
[![Platform](https://img.shields.io/badge/Platform-Windows%20x64-0078D6?logo=windows)](#构建与运行)
[![Crates](https://img.shields.io/badge/Workspace-23%20crates-blueviolet)](ARCHITECTURE.md)
[![MCP](https://img.shields.io/badge/MCP-46%20tools-10B981)](docs/MCP.md)
[![License](https://img.shields.io/badge/License-MIT-green)](LICENSE)

[快速开始](GETTING-STARTED.md) · [架构说明](ARCHITECTURE.md) · [反射加载注入](docs/REFLECTIVE-INJECTION.md) · [加密与密钥](ENCRYPTION.md) · [RVA 适配](RVA-ADAPTATION.md) · [文档索引](docs/README.md)

</div>

---

WxLink 是一个运行在 Windows 上的微信 4.x 工具集，用纯 Rust（23 个 crate）编写，把聊天记录读取、离线备份检索、桌面端界面、AI 自动回复、MCP 接入、防撤回和微信界面增强做在了一起。

支持的微信版本：**4.2.1.57**（主力验证：发送 / 防撤回 / 界面增强）、**4.1.15.56**（发送已验证）、**4.2.1.52**（只读已验证）、**4.2.0.52**（profile 见 `profiles/`）。

---

## 主要功能

- **零注入读消息与解密备份**：直接从微信内存拿到 SQLCipher 4 密钥，在本地把分片库解密成临时快照来查，支持 WAL 增量更新。读消息、搜聊天记录、发现会话都不需要注入 DLL。
- **双模式注入（反射加载 / 标准加载）**：写操作（发消息、防撤回、界面增强）支持两种加载方式：
  - **反射加载（`reflective`）**：手动映射 PE 到微信私有内存，不走 `LoadLibrary`，不进系统模块表（PEB `Ldr`）。
  - **标准加载（`standard`）**：常驻 DLL 注入，使用中性版本信息、哈希内核对象名和精简导出表，减少驻留特征；通过心跳和宿主句柄看门狗自动卸载。
- **防撤回与界面增强**（默认关闭，策略由 `profiles/<version>.toml` 维护）：
  - **防撤回**：通道1 零注入只读留档；通道2 拦截指定或全部会话的下行撤回通知并保留原消息，只改写单个 `revokemsg` 的 `E8` 调用点偏移。
  - **气泡增强**：在微信聊天气泡旁直接显示精确到秒的发送时间、发送者 `wxid` 以及群主/群管理标识（基于 protobuf 解析群管理员与单调 DP 消息行对齐）。
  - 两者共用单个标准 `LoadLibrary` 泵与心跳自卸机制，断连、失联或关闭后自动清标签、还原调用点并卸载模块。
- **多账号识别与隔离**：默认按 `(最新 .db/.db-wal 写入时间, 总字节数)` 选择活跃账号，支持 `WXLINK_ACCOUNT_DIR` 显式指定（无效路径直接报错不静默切号）。多开时内存密钥扫描按工作集降序依次尝试多个响应中 `Weixin.exe`（最多 6 个 PID）。SQLCipher 密钥按 `salt` 存储，本机 `wxid` 与图片 V2 密钥缓存按 `account_root` 分桶；历史读取、扩展库查询与智能体摘要均校验 `account_id` 防止跨账号混读。
- **桌面端 GUI**：基于 `eframe` 的原生 Windows 窗口，带实时会话列表、气泡消息流、「数据浏览」页（实时快照或本地备份读取通讯录/好友、朋友圈、收藏夹、群成员）、配置窗口（含智能体 `[agent]` 开关与「微信本体增强」专页）、待审批草稿箱、离线档案页和系统托盘。
- **46 个 MCP 工具与实时推送**：可直接接入 Claude Desktop、Cursor 等客户端，支持读写、搜索、实时通讯录/好友/朋友圈/收藏夹/群成员只读查询、导出、监控推送、自动回复控制、离线档案查询和外部 UIA 操控。
- **CLI / MCP / GUI 统一访问控制**（默认关闭）：独立 `access-policy.toml` 按主体分别控制读消息、读通讯录、导出、发送、改配置与改策略权限，开启后默认禁止 AI 自行放宽白名单或改策略；CLI/MCP/GUI 共用同一套判定，bot 自动回复不受此表影响（见 [访问控制](docs/ACCESS-CONTROL.md)）。
- **AI 自动回复与智能体模式**：支持 OpenAI 兼容接口对话、多轮上下文预算控制、人设（默认「阿宁」）、跨消息情绪与长期记忆、草稿审批（`draft_mode`）、调用配额和配置热重载；开启 `[agent]` 后启用原生 Function Calling（流式 SSE `delta.tool_calls` 组装 + 不支持 `tools` 的接口自动降级）与 9 工具 ReAct 循环（查时间、查状态、读写记忆、自动心情调整与去重、检索历史、查群成员，以及默认关闭的朋友圈/收藏夹只读检索）。详情见 [Bot 文档](docs/BOT.md)。
- **纯离线档案、扩展库与导出**：离线聊天档案（`wxlink archive` / Catalog）在不启动微信的情况下检索已备份的消息与图片，支持导出 HTML / Markdown / JSON / CSV / SQLite、静态网页和加密 `.wxarc` 压缩包；离线扩展库（`wx_vault_*`）读取 `dbbackup` 备份仓库，提供朋友圈、收藏夹、通讯录/好友、群成员和撤回记录查询。

---

## 界面预览

| 实时会话与自动回复 | 纯离线档案模式 |
|---|---|
| ![桌面端实时视图](shots/final-demo.png) | ![纯离线档案模式](shots/final-offline.png) |

| 离线档案检索与图片预览 | 数据备份与导出 |
|---|---|
| ![聊天档案库](shots/catalog-records.png) | ![数据与备份](shots/catalog-backup.png) |

---

## 工作方式

```mermaid
flowchart LR
    GUI["wxlink-gui 桌面端"] --> ENG["wxlink-engine 服务"]
    MCP["wxlink-mcp (46 工具)"] --> ENG
    CLI["wxlink-cli 命令行"] --> RO["只读解密快照"]
    BOT["wxlink-bot 自动回复"] --> RO
    ENG --> RO
    RO -. "读取 SQLCipher 4 + 内存密钥" .-> DB[("微信本地数据库")]
    ENG -- "反射注入 / 标准注入" --> WX["Weixin.exe"]
    GUI & MCP & CLI --> OFF["离线档案 / 朋友圈 / 收藏 / .wxarc"]
```

- **读取与解密**：基于 SQLCipher 4（`AES-256-CBC + HMAC-SHA512`）做只读快照解密与 WAL 增量帧更新，并发查询相互隔离，不往微信进程注入代码；支持 V0/V1/V2 `.dat` 图片（含私有 `wxgf`/HEVC）纯内存解码与离线 `kvcomm` 密钥派生。
- **写入**：统一由 `wxlink-engine` 串行调度，受白名单、版本校验、频率限制与 `access-policy.toml` 保护。
- **注入载荷**（`wxlink-payload`）内的微信内部调用均包在 C 层 SEH 里，卸载前确认调用点已还原、无在途线程后再释放模块；采用静态 CRT（`+crt-static`）、`/Brepro` 与路径归一化实现可复现构建。
- **离线命令与界面**（`wxlink-cli` / `wxlink-gui` / `wxlink-mcp`）支持 `--no-default-features` 单独编译，完全不带注入依赖。

### 发布产物一览（完整包 8 个文件 + `SHA256SUMS.txt`）

| 文件 | 用途 |
|---|---|
| `wxlink-gui.exe` | 桌面控制台（实时会话、数据浏览、配置、草稿箱、纯离线档案） |
| `wxlink-engine.exe` | 后台守护引擎（串行调度、快照缓存、Bot 监督、防撤回与界面增强桥接） |
| `wxlink.exe` | 全功能 CLI（体检、初始化、备份、解密、导出、扫描适配、访问控制、校验清单） |
| `wxlink-ctl.exe` | 轻量引擎控制客户端 |
| `wxlink-mcp.exe` | MCP 协议服务端（stdio，接入 Claude Desktop / Cursor 等） |
| `wxlink-bot.exe` | 独立自动回复守护进程 |
| `inject.exe` | 注入辅助启动器（标准 / 反射加载） |
| `wxlink_payload.dll` | 微信进程内载荷（发送、防撤回单点拦截、原生 Qt 标签绘制） |

更多实现细节见 [架构说明](ARCHITECTURE.md)、[反射加载注入](docs/REFLECTIVE-INJECTION.md)、[加密与密钥](ENCRYPTION.md) 和 [RVA 适配](RVA-ADAPTATION.md)。

---

## 构建与运行

> **杀毒软件提示**：本项目包含内存只读扫描、跨进程加载模块（`inject.exe`、`wxlink_payload.dll`）与可选 `E8` 单点防撤回改写，未进行商业代码签名时**容易被 Windows Defender 或第三方杀毒软件误报、拦截或直接删除文件**。使用或构建前请先**临时关闭杀毒软件实时保护**，或仅将**本项目程序目录**（如 `target\release` 或安装目录）加入信任/排除项。**操作前请先核对 `SHA256SUMS.txt` 校验值，切勿将整个 `%TEMP%` 目录加入排除项。** 详细说明见 [发布与签名](docs/RELEASE.md#defender-误报处理) 与 [免责声明](DISCLAIMER.md)。

项目统一通过 **`build.bat`** 构建（自动配置 MSVC 环境，测试自动隔离临时目录）。

```powershell
# 运行全量测试
cmd /c "build.bat test"

# 快速类型检查
cmd /c "build.bat check"

# 运行完整本地离线 CI（依赖检查 + fmt + Clippy + 离线测试 + 全量测试 + cargo-deny）
powershell -ExecutionPolicy Bypass -File ci.ps1 -Offline

# 发布构建
cmd /c "build.bat build --release --workspace --locked"

# 只读体检 / 生成校验清单 / 编译纯离线 MCP
.\target\release\wxlink.exe doctor
.\target\release\wxlink.exe checksums --out target\release\SHA256SUMS.txt
cmd /c "build.bat build --release -p wxlink-mcp --no-default-features --locked"
```

### 启动

```powershell
# 初始化默认配置
.\target\release\wxlink.exe init

# 启动后台服务和桌面端
.\target\release\wxlink-engine.exe
.\target\release\wxlink-gui.exe

# 切换到反射加载注入（也可在 bot-config.toml 顶层写 inject_mode = "reflective"）
$env:WXLINK_INJECT_MODE = "reflective"
.\target\release\wxlink-engine.exe

# 多账号或自定义微信数据盘：显式指定账号根目录或其下的 db_storage（不设则按最近 .db/.db-wal 写入时间自动选号）
$env:WXLINK_ACCOUNT_DIR = "D:\xwechat_files\wxid_example_abcd"
.\target\release\wxlink-engine.exe

# 纯离线打开桌面端
.\target\release\wxlink-gui.exe --offline

# 优雅停止后台服务
.\target\release\wxlink.exe engine stop
```

### 微信升级后适配 RVA

```powershell
wxlink scan    # 扫描微信进程和 DLL 特征
wxlink adapt   # 生成新版本 profile 草稿
```

发布流程见 [docs/RELEASE.md](docs/RELEASE.md)。

### 接入 MCP 客户端

```json
{
  "mcpServers": {
    "wxlink": {
      "command": "C:\\path\\to\\wechat-mcp\\target\\release\\wxlink-mcp.exe"
    }
  }
}
```

---

## 已实现的 46 个 MCP 工具

> 完整参数说明见 [docs/MCP.md](docs/MCP.md)。源码共声明 46 个工具；默认 `tools/list` 暴露 44 个（`wx_uia_send` / `wx_uia_draft` 两个 UIA 写工具默认隐藏；若开启访问控制，被禁的非豁免工具也会同步从列表隐藏），开启 `[mcp].enable_uia_write = true` 后为 46 个，纯离线构建（`--no-default-features`）为 11 个。

| 分组 | 工具 |
|---|---|
| **实时读写与状态 (7)** | `wx_status` · `wx_sessions` · `wx_read` · `wx_search` · `wx_tables` · `wx_send` · `wx_backup` |
| **实时扩展库与通讯录 (4)** | `wx_contacts` · `wx_moments` · `wx_favorites` · `wx_group_members` |
| **离线档案与扩展库 (9)** | `wx_catalog_conversations` · `wx_catalog_search` · `wx_catalog_timeline` · `wx_catalog_stats` · `wx_vault_moments` · `wx_vault_favorites` · `wx_vault_group_members` · `wx_vault_contacts` · `wx_vault_recalls` |
| **实时消息推送 (4)** | `wx_watch_start` · `wx_watch_stop` · `wx_watch_status` · `wx_selftest_push` |
| **后台批量导出 (3)** | `wx_export_start` · `wx_export_status` · `wx_export_cancel` |
| **自动回复、配置与权限自查 (12)** | `wx_bot_start` · `wx_bot_stop` · `wx_bot_status` · `wx_bot_mute` · `wx_bot_test` · `wx_bot_mood` · `wx_bot_drafts` · `wx_bot_approve` · `wx_bot_reject` · `wx_config_get` · `wx_config_set` · `wx_access_status` |
| **外部 UIA 操作 (7)** | `wx_uia_status` · `wx_uia_conversations` · `wx_uia_messages` · `wx_uia_search` · `wx_uia_open` · `wx_uia_draft` · `wx_uia_send` |

> 「实时扩展库与通讯录」4 个工具需要 engine 在线，但固定走零注入 `readonly_snapshot` 实时解密快照（即使 engine 切到实验 `resident_payload` 模式也不注入），不加载 payload、不发送消息、无需先用 `dbbackup` 备份。其中 `wx_contacts` 默认 `kind="friend"` 只列真实好友（排除 `local_type=3` 非好友群成员缓存）。

---

## 更多文档

- [快速开始](GETTING-STARTED.md) · [Bot 文档](docs/BOT.md) · [访问控制](docs/ACCESS-CONTROL.md) · [文档总索引](docs/README.md) · [问题记录](docs/LESSONS.md)
- [项目约束](AGENTS.md) · [当前状态](PROJECT-STATE.md) · [发布与签名](docs/RELEASE.md) · [路线图](ROADMAP.md)
- [免责声明](DISCLAIMER.md) · 许可证：[MIT](LICENSE)
