# 快速开始

**5 分钟把 wxlink 用起来。**

---

## 前提

| 项 | 要求 |
|---|---|
| 微信版本 | **4.2.1.57**（当前开发/实测版本）。`profiles/` 同时支持 4.1.15.56、4.2.0.52、4.2.1.52；其他版本请用 `wxlink adapt` 适配后用 `wxlink doctor` 确认 |
| 系统 | Windows 10/11 x64 |
| 微信状态 | 需运行并已登录 |
| 运行时 | **无需安装**任何额外组件（已静态链接 CRT）|

---

## 第一步：构建（仅首次）

```powershell
cd wechat-mcp
.\build.bat build --release --workspace --locked
```

需要 Rust 和 MSVC BuildTools。首次开发见[开发环境与常用命令](docs/engineering/development.md)。正式发布的可复现构建与 Authenticode 签名见 [发布 runbook](docs/RELEASE.md)。

构建产物在 `target\release\`：

```
wxlink.exe           CLI（status / doctor / read / send / scan / adapt / export-chat ...）
wxlink-engine.exe    常驻服务（唯一注入方，命名管道）
wxlink-gui.exe       桌面端
wxlink-mcp.exe       MCP 服务器（声明 46 个工具，默认列出 44 个）
wxlink-bot.exe       独立自动回复守护进程（可选）
wxlink-ctl.exe       管道调试客户端
inject.exe           注入器
wxlink_payload.dll   注入到微信的 DLL（构建后也有一份在 target\debug|release 供开发使用）
```

`wxlink.exe doctor` 可以一条命令只读体检整条链路（不注入、不改配置）。

---

## 第二步：安装

```powershell
.\target\release\wxlink.exe install
```

程序默认装到独立的 `%LOCALAPPDATA%\Programs\WxLink`，用户数据默认在 `%LOCALAPPDATA%\WxLink`（两者不允许相同或互相嵌套）。可以分别指定：

```powershell
.\target\release\wxlink.exe install --dest "D:\tools\wxlink" --data-dir "D:\WxLinkData"
```

安装命令会：

1. 检查产物是否齐全（8 个 exe/dll）；
2. 先在暂存目录组装完整程序，并用暂存区自带的独立数据根跑 `doctor --paths-only` 自检（不探测微信）；
3. 自检通过后幂等初始化数据目录（若尚无 `config/bot-config.toml`，写入 bot 关闭的安全默认配置；已有配置绝不覆盖）；
4. 逐文件原子替换进程序目录（失败回滚），按 `.wxlink-install.json` 清单清理旧版残留程序文件（不动用户自己放的文件）；
5. 生成带 `WXLINK_DATA_DIR` 环境变量的 `mcp-config.json`。

已有安装时加 `--force` 升级（若有正在运行的 wxlink 程序请先退出，避免文件被占用；升级失败会自动回滚已替换文件）。只想手工初始化或核对数据目录时可用：

```powershell
wxlink init --data-dir "D:\WxLinkData"     # 幂等创建目录与安全默认配置，不改已有配置
wxlink paths --data-dir "D:\WxLinkData"    # 预览实际使用的全部路径（不建目录）
wxlink doctor --paths-only --data-dir "D:\WxLinkData"
```

### 开发签名 / Defender 误报排查（可选）

```powershell
.\target\release\wxlink.exe defender            # 只读检查：签名状态 / VERSIONINFO / SHA256
.\target\release\wxlink.exe defender --sign-dev # 用本地开发证书重签全部产物
.\target\release\wxlink.exe checksums --out target\release\SHA256SUMS.txt  # 生成发布校验清单
.\target\release\wxlink.exe checksums --verify target\release\SHA256SUMS.txt  # 按清单校验
```

---

## 第三步：试一下

```powershell
cd $env:LOCALAPPDATA\wxlink

# 1. 看微信在不在
.\wxlink.exe status

# 2. 读消息
.\wxlink.exe read demo_alias 20

# 3. 发消息（会落库，不可撤销）
.\wxlink.exe send filehelper "测试"
```

`filehelper` 是微信的「文件传输助手」，发给自己，适合测试。

---

## 第四步：接 MCP 客户端

安装脚本生成了 `mcp-config.json`：

```json
{
  "mcpServers": {
    "wxlink": {
      "command": "C:\\Users\\<你>\\AppData\\Local\\wxlink\\wxlink-mcp.exe",
      "args": [],
      "env": {}
    }
  }
}
```

把这个片段合并到你的 MCP 客户端配置里。常见位置：

| 客户端 | 配置文件 |
|---|---|
| Claude Desktop | `%APPDATA%\Claude\claude_desktop_config.json` |
| Cursor | `.cursor/mcp.json`（项目级）或全局配置 |
| 其他 | 见各自文档 |

重启客户端后，默认能看到 44 个工具（开启 `[mcp].enable_uia_write = true` 后为全部 46 个；纯离线 `--no-default-features` 构建为 11 个本地工具；若开启访问控制，被禁工具也会从列表隐藏；完整参数表见 [docs/MCP.md](docs/MCP.md)）。

---

## MCP 工具一览（46 个）

| 工具 | 作用 | 需要 engine |
|---|---|---|
| `wx_status` | 检查微信/注入物/engine/bot 状态。**建议每次会话先调这个** | 否（本地）|
| `wx_access_status` | 查看访问控制是否开启及当前 AI/MCP 的 8 项生效权限、策略路径与损坏状态（被 `access_denied` 拒绝后自查用，永不被拦截） | 否（本地）|
| `wx_search` | 按关键字搜 `contact` 表（不过滤好友类型，匹配 alias/备注/昵称/wxid，返回轻量结果） | 是 |
| `wx_read` | 读会话历史消息（自动跨库合并）| 是 |
| `wx_sessions` | 最近活跃会话（绕开 `SessionTable`，安全）| 是 |
| `wx_contacts` | 实时只读通讯录/好友：默认 `kind="friend"` 只列真实好友（排除 `local_type=3` 群成员缓存），支持 8 类 `kind`。固定走零注入 `readonly_snapshot` 快照（即使 engine 处于实验 `resident_payload` 模式也不注入），无需先备份 | 是（零注入快照）|
| `wx_moments` | 实时只读朋友圈时间线（支持正文/分享标题/分享链接搜索、作者与时间过滤），固定零注入 `readonly_snapshot` 快照，无需先备份 | 是（零注入快照）|
| `wx_favorites` | 实时只读收藏夹（类型/标签/关键字/时间过滤，含 `contacts_available` 降级标记），固定零注入 `readonly_snapshot` 快照，无需先备份 | 是（零注入快照）|
| `wx_group_members` | 实时只读群成员列表（`group` 支持群 wxid 或唯一精确群名/备注），固定零注入 `readonly_snapshot` 快照，不刷新在线成员、不注入 | 是（零注入快照）|
| `wx_catalog_conversations` / `wx_catalog_search` / `wx_catalog_timeline` / `wx_catalog_stats` | 离线只读已有 Catalog：列会话、跨年检索、时间线、统计覆盖。微信/engine 没开也能用；不建库、不写库 | 否（本地）|
| `wx_vault_moments` / `wx_vault_favorites` / `wx_vault_group_members` / `wx_vault_recalls` | 离线只读 dbbackup 明文对象或解密目录：朋友圈、收藏夹、群成员、本地撤回归档。微信/engine 没开也能用；MCP 不写库、不联网（媒体解密与撤回同步走 CLI）| 否（本地）|
| `wx_vault_contacts` | 离线只读通讯录/好友目录（8 类 `kind`、显示名/昵称/备注/alias/wxid 搜索），读 `contact.db` 本地备份或快照，离线可用 | 否（本地）|
| `wx_uia_status` / `wx_uia_conversations` / `wx_uia_messages` / `wx_uia_search` / `wx_uia_open` / `wx_uia_draft` / `wx_uia_send` | 外部 UIA＋窗口消息：读当前桌面微信可见界面、切会话、写草稿、备用发送。不注入、不需要 engine；搜索/写入可能激活微信，`wx_uia_send`/`wx_uia_draft` 默认关闭隐藏，开启 `[mcp].enable_uia_write = true` 后过 `allow`/限流/审计且结果不确定时禁止重试。详见 [UIA 路线](docs/UIA.md) | 否（本地，但需要交互桌面上有真实微信窗口）|
| `wx_send` | 发消息（白名单来自 engine 配置，见下）| 是 |
| `wx_tables` | 列库里的表 + 行数 | 是 |
| `wx_backup` | 导出明文 SQLite/HTML/JSON 等 | 是 |
| `wx_export_start` / `wx_export_status` / `wx_export_cancel` | 后台批量导出（HTML/Markdown/JSON/CSV/SQLite、媒体、增量）| 是 |
| `wx_watch_start` / `wx_watch_stop` / `wx_watch_status` | 后台推送新消息（`notifications/message`），替代已移除的阻塞式 `wx_watch` | 是（本地订阅）|
| `wx_selftest_push` | 自测推送通路（需 `WXLINK_ALLOW_SELFTEST=1`）| 否（本地）|
| `wx_bot_start` / `wx_bot_stop` / `wx_bot_status` | 自动回复启停与状态（默认 dry-run）| 是 |
| `wx_bot_mute` | 单会话静音 / 解除人工接管倒计时 | 是 |
| `wx_bot_test` | 沙盒试算回复（不发送、不改状态）| 是 |
| `wx_bot_mood` | 心情与长期记忆（MoodBook）| 是 |
| `wx_bot_drafts` / `wx_bot_approve` / `wx_bot_reject` | `draft_mode` 待审批草稿队列：列出 / 批准发送 / 拒绝（批准会重查白名单与版本护栏）| 是 |
| `wx_config_get` / `wx_config_set` | 读写 `bot-config.toml`（校验失败不落盘）| 是 |

### `wx_send` 的白名单是硬性要求

白名单**只能**来自 engine 使用的 `bot-config.toml` 里的 `allow = [...]`，
MCP 调用方无法通过参数绕过。`allow` 为空时拒绝一切发送。

先 `dry_run` 确认识别对了：

```json
{ "name": "wx_send", "arguments": { "target": "张三", "text": "hi", "dry_run": true } }
```

返回会告诉你解析到的 wxid；确认无误后去掉 `dry_run` 再发。

---

## 命令行完整用法

```
wxlink status                       检查微信进程
wxlink doctor [--json]              只读体检整条链路（不注入）
wxlink adapt <dll> --from <profile> --out <profile>  按旧 profile 生成新版本候选 profile
wxlink discover                     找 SQLite 句柄（注入并体检）
wxlink sql <db> <SQL>               执行只读 SQL
wxlink read <会话> [条数]            读历史消息（默认 20）
wxlink send <wxid> <文本> [--dry-run]  发消息（危险；直连同样查 allow 白名单；--dry-run 只预检不发）
wxlink access <status|check|enable|disable|set|audit>  查看/自检/调整 CLI·MCP·GUI 访问控制策略
wxlink sessions [条数]               最近活跃会话
wxlink watch [秒数] [--only a,b]    监控新消息（默认 10 秒）
wxlink scan <dll> <rva>             分析 DLL 函数（升级适配用）
wxlink backup <会话> <输出>          备份会话（跨分片合并，支持多格式）
wxlink export-chat [选项]            导出 HTML/MD/JSON/CSV/SQLite（支持媒体与增量）
wxlink archive <list|search|pack|unpack>  离线个人归档：列出/检索导出会话，加密打包/解包 .wxarc
wxlink ratelimit                    查看限流配置与状态
wxlink resident [on|off]            常驻注入模式
wxlink modules [--all]              列出微信已加载模块
wxlink tables <库>                   列出表与行数
wxlink types [--all] [--sample]     消息类型分布普查
wxlink selftest [条数]               用真实消息验证解析覆盖率
wxlink install [--dest 目录] [--force]  安装并生成 MCP 配置
wxlink defender [--dir 目录] [--sign-dev]  签名/VERSIONINFO 检查与本地开发签名
wxlink checksums [--dir 目录] [--out 文件] [--verify 文件]  生成/校验 8 个产物的 SHA256 清单

调试:
  -v / --verbose                   基本日志
  -vv                             详细（含耗时）
  -vvv                            极详细
  WXLINK_DEBUG=1|2|3              同 -v / -vv / -vvv
```

### 监控只盯特定会话（快很多）

```powershell
# 全量监控（572 张表）
.\wxlink.exe watch 60

# 只盯一个人（4 张表）
.\wxlink.exe watch 60 --only demo_alias

# 盯多个
.\wxlink.exe watch 60 --only 张三,李四
```

---

## 常见问题

### 「微信没有运行」

微信没启动，或进程名不是 `Weixin.exe`。跑 `wxlink.exe status` 看进程列表。

### 「找不到库 xxx.db」

**微信按需加载数据库。** 刚启动时 `message_3.db` 可能还没打开。

解决：在微信里点开那个会话，库就会被加载。

### 「注入器不存在」

`inject.exe` 没复制过去。检查安装目录下有没有 `tools\inject.exe`。

或者用环境变量指定：

```powershell
$env:WXLINK_INJECTOR = "D:\path\to\inject.exe"
```

### 消息读不全 / 最新消息读不到

同一个会话的消息**分散在 4 个库里**（见 [STORAGE.md](STORAGE.md)）。
我们的代码自动跨库合并，如果还是不全，检查是不是有的库没被微信打开。

### `wx_sessions` 怎么绕开 `SessionTable`

`SessionTable` 会让微信崩溃（永久禁用）。`wx_sessions` 改用 contact 反查 +
`message_*.db` 时间戳发现最近活跃会话，数值上会包含少量已删好友的残留表。
详细记录见 [SQL 崩溃事故记录](docs/incidents/2026-11-10-sql.md) 与 [会话发现](docs/SESSIONS.md)。

### 发消息很慢 / 提示超时

单次操作约 350ms（注入 + DLL 加载）。如果明显更慢：

1. 用 `-vv` 看耗时分布
2. 检查 `%TEMP%\wxlink-payload.log` 有没有报错

### 升级微信后失灵

**每个版本都要重新适配 RVA**（偏移会变）。engine 的版本护栏会在发现新
`Weixin.dll` 时暂停发送与自动回复，并在 status / 日志里提示下一步。

做法：

```powershell
# 1. 先体检，确认当前微信版本与 profile 状态
.\wxlink.exe doctor

# 2. 以相邻已验证版本为模板生成候选 profile（verified 会保持 false）
.\wxlink.exe adapt "<新dll路径>" --from profiles\4.2.1.57.toml --out profiles\<新版本>.toml

# 3. 按输出提示逐步验证，全部通过后再把 [global].verified 改为 true
.\wxlink.exe discover
.\wxlink.exe sql "contact.db" "SELECT 1"
.\wxlink.exe send filehelper "test"
```

详细流程和避坑见 [RVA 适配](RVA-ADAPTATION.md)。

---

## 安全说明

### 这个工具做了什么

- 把一个小 DLL 注入到微信进程
- 通过微信自己的函数读数据库、发消息
- **不修改微信安装目录的任何文件**

### 不做什么

- ❌ 不 hook 任何微信函数（历史教训：hook 高频函数导致崩溃）
- ❌ 不向 wxlink 自己的服务器上传数据（若在 `bot-config.toml` 配置并开启 LLM，回复所需的聊天上下文会发送到你指定的模型接口）
- ❌ 不修改系统设置

### 风险自担

这类工具**违反腾讯服务条款**（ToS 8.2.1.2 / 4 / 6 / 7）。

已知封号先例：WeChatFerry 项目的 issue #422 / #426。

**如果你的微信号有重要价值，建议用小号测试。**
