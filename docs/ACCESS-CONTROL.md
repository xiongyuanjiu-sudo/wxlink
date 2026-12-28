# 访问控制（CLI / MCP / GUI / 管道客户端共用一套策略）

## 一句话说清它是什么

访问控制管的是「**谁从外面调进来、能干什么**」：本机敲的 `wxlink` 命令、AI 客户端经 MCP 调的工具、GUI 上点的按钮、以及其它连 engine 命名管道的程序。

CLI 和 MCP **不是两套东西，就是一套权限模型**：策略只存一份（`access-policy.toml`），判断只写一个函数（`wxlink_paths::access`），CLI、MCP、engine、GUI 在各自真正动手前调同一个函数。差别只在各自拦自己的入口：

- CLI 在分发子命令前拦本地直连命令；命令转发给 engine 时，engine 管道侧还会再查一次。
- MCP 在列出工具（`tools/list`）和调用工具（`tools/call`）两处拦：被禁的工具直接从列表里藏起来，客户端拿着缓存清单硬调也会被拒；MCP 转发给 engine 的请求还会被 engine 再查一次。
- GUI 第 7 个配置分类「访问控制」就是这份文件的可视化编辑器，改完立即生效，不用重启 engine 或 MCP。

**默认总开关 `enabled = false`（包括策略文件还不存在的时候）**：不做任何额外拦截，现有用法完全不变。

## 为什么 MCP 比 CLI 更需要加这道门

AI 会读到不可信内容（网页、公众号文章、别人发来的消息）。提示词注入一旦得逞，AI 会「替别人办事」，最典型的就是**自己给自己提权**：

- 没有这道门时，AI 可以调 `wx_config_set` 把 `bot-config.toml` 里的 `allow` 改成 `["*"]`（所有人都能发），或者把 `[mcp].enable_uia_write` 改成 `true`（把默认关着的 UIA 写工具放出来），甚至能把 `draft_mode` 改成 `false`（草稿不用人审直接发）。
- AI 也可以循环调 `wx_contacts`、`wx_moments`、`wx_favorites`、`wx_backup` 把通讯录、朋友圈、收藏和明文库整批拉走。

所以策略文件**故意不放进 `bot-config.toml`**，单独存 `access-policy.toml`：这样 AI 没法用 `wx_config_set` 顺手把访问控制本身关掉或改掉。同时「放宽安全限制 / 改访问策略」这项能力（`change_policy`）对 `mcp` 和 `other` **默认关闭**，对 `cli` 和 `gui` 默认开启。

诚实说一句边界：这防的是误操作、按规则调用的脚本、以及被提示词带着走的 AI 越权。它**防不住同一个 Windows 用户下的恶意程序直接拿文本编辑器改 `access-policy.toml`**——防那个要靠操作系统账号隔离和目录 DACL（策略文件与审计文件都会收紧为仅当前用户和 SYSTEM 可访问），不是靠应用层配置文件。把 MCP 接给不可信 Agent 时，AI 客户端宿主侧的工具白名单仍然建议配上，算多一层保险。

## 管什么、不管什么

| 管（交互式入口） | 不管（继续走原有治理） |
|---|---|
| CLI 子命令、`wxlink send`（含 engine 不在时的直连发送）、`wxlink access` 写操作 | **bot 自动回复**：它继续走自己的 `targets`（监控谁）、`allow`（发给谁）、`draft_mode`（先审后发）、`rate-limit.toml` 限流和 LLM 配额，不受这张交互式权限表影响。这样你开了访问控制也不会把自动回复弄坏 |
| MCP 全部工具（含离线的 `wx_catalog_*`、`wx_vault_*` 和本机 UIA 工具） | `rate-limit.toml` 限流本身、`allow` 发送白名单本身、`sqlguard` SQL 只读护栏、版本护栏（`send_paused`）照旧生效，访问控制是叠加上去的另一道门，不替代它们 |
| GUI 手动触发的引擎操作（通过管道统一判） | 微信进程内的 payload 行为与 bot 后台轮询 |

## 文件在哪

- 策略文件：默认与 `bot-config.toml` 同目录，文件名 `access-policy.toml`（标准运行目录下通常是 `<运行根>/config/access-policy.toml`）。
  - 环境变量 `WXLINK_ACCESS_POLICY` 非空时优先用该路径（测试隔离和脚本常用）。
  - CLI/MCP 也会识别 `--config` / `--data-dir` 等路径参数推导同目录策略文件。
- 审计文件：策略在 `config/` 目录下时写到同级 `../data/access-audit.jsonl`（即 `<运行根>/data/access-audit.jsonl`），否则放在策略同目录的 `access-audit.jsonl`。环境变量 `WXLINK_ACCESS_AUDIT` 可覆盖。
- 备份文件：每次覆盖已存在的策略文件前，先把旧内容写到同目录 `access-policy.toml.bak`。

## 四类主体与 8 项能力

四类主体（`AccessPrincipal`）：

| 标识 | 含义 | 怎么认定 |
|---|---|---|
| `cli` | 本机 `wxlink` 命令行 | CLI 本地门禁直接用 `Cli`；CLI 发 engine 请求时带 `client_origin="cli"` |
| `mcp` | AI / MCP 客户端 | MCP 本地工具门禁直接用 `Mcp`；MCP 发 engine 请求时带 `client_origin="mcp"` |
| `gui` | 桌面界面手动操作 | GUI 发 engine 请求时带 `client_origin="gui"`；GUI 本地编辑策略按 `Gui` |
| `other` | 其它管道客户端（含自己写脚本直连 engine 命名管道的程序） | 请求里没带 `client_origin` 或值不认识时按 `other` 算（保守默认） |

注意：`client_origin` 是**调用方自报的来源标记**，用来防误用和防守规矩的 AI 提权，不是密码学身份认证（同用户恶意进程可以伪造它）。所以默认规则对 `other` 和 `mcp` 一样把 `change_policy` 关了。

8 项能力（`AccessCapability`）与默认生效值（「默认」指策略里没显式写这一项时的取值，**前提仍是 `enabled = true`**）：

| 键名 | 中文名 | cli 默认 | gui 默认 | mcp 默认 | other 默认 | 管什么 |
|---|---|---|---|---|---|---|
| `read_chat` | 读聊天消息 | 开 | 开 | 开 | 开 | 会话列表、聊天消息、媒体读取、watch 订阅变更、撤回归档查询 |
| `read_contacts` | 读通讯录/扩展 | 开 | 开 | 开 | 开 | 好友/通讯录/群成员/朋友圈/收藏读取、联系人关键字搜索、`wx_tables` 列库表、vault 扩展查询 |
| `export_data` | 导出/备份/解密 | 开 | 开 | 开 | 开 | 导出明文库/聊天记录落盘、后台批量导出与取消、`dbbackup` 写盘/恢复/打包/prune、解密落盘、迁移与归档写盘 |
| `send_message` | 发消息/写草稿 | 开 | 开 | 开 | 开 | 真实发送、批准草稿、UIA 发送/写草稿/清草稿（以及有切会话副作用的 CLI `uia open/search`）；`dry_run=true` 纯预检豁免 |
| `manage_config` | 配置与运行开关 | 开 | 开 | 开 | 开 | 读 `bot-config`（`wx_config_get` 含 `api_key`）、普通配置保存、bot 启停/静音/心情/试算/草稿列表与丢弃、`profile_recall_set`、`bot_models` |
| `change_policy` | 放宽白名单/改策略 | 开 | 开 | **关** | **关** | 放宽 `allow`、开启 UIA 写/常驻注入、关闭 `draft_mode`，或修改本策略文件 |
| `inject_ops` | 直连注入维护 | 开 | 开 | 开 | 开 | CLI 直连 `sql`、`selftest`/`key` 扫密钥、`resident`、`recall-guard`、`scan`/`adapt`、`read_mode_set` 切换读取后端 |
| `process_control` | 进程与安装操作 | 开 | 开 | 开 | 开 | `engine stop`、`shutdown`、`install` 覆盖安装、`defender` 证书/排除项变更 |

子表键名写错（比如 `send_mesage`）、类型写错（比如 `send_message = "off"`）会被严格拒绝（`deny_unknown_fields`），不会静默忽略当成没写。

## 各入口具体映射

### CLI 子命令（本机门禁，`principal = cli`）

所有一级子命令在代码里有穷举单测（37 个一级子命令字面量 + 未知命令兜底）守着，不会漏归类。通用豁免优先于下表：无参数、任意位置带 `-h`/`--help`、`args[1]` 为 `help` 时都豁免。

| 归属能力 | 命令与二级子命令细则 |
|---|---|
| 纯诊断豁免（不受 access 门禁拦） | `status`、`doctor`（只读诊断）、`paths`、`ratelimit`、`checksums`、`modules`；`vault` / `archive` / `uia` / `catalog` 不带二级子命令的裸调用（只打印用法退出 0） |
| `access` 自管 | `status`、`check`、`audit` 只读直接可用；`enable`、`disable`、`set` 写前检查 `cli.change_policy`（被拒或 `conflict` 退出非零，不写文件，提示「可用本机文本编辑器编辑 `<路径>`」并记 `entry="cli:access"` 审计）。策略文件损坏时这 3 个写子命令也拒绝并提示手动编辑，不往坏文件上叠写 |
| `send_message` | `send`（无 `--dry-run` 时；带 `--dry-run` 豁免门禁但仍查 `allow`）、`drafts approve`；`uia send` / `uia draft` / `uia clear` / `uia open` / `uia search` 及未知 `uia` 二级子命令（`open`/`search` 有切换桌面会话副作用） |
| `read_chat` | `read`、`sessions`、`watch`；`uia status` / `uia chats` / `uia read` / `uia messages` / `uia conversations`；`vault recalls`；`archive` 的 `list`/`check`/`info`/`search`/`timeline` 及未知 `archive` 二级子命令（只读优先）；`catalog` 的 `chats`/`conversations`/`list`/`rules` 及未识别 `catalog` 子命令 |
| `read_contacts` | `discover`、`types`、`tables`（以及防御性映射的 `search`，CLI 当前无顶层 `search` 子命令）；`vault` 的 `list-dbs`/`contacts`/`moments`/`favorites`/`group-members` 及未知 `vault` 二级子命令 |
| `export_data` | `backup`、`pull`、`export-chat`、`decrypt`、`export`、`dbbackup`（统一归导出含 `list`/`status`）、`migrate`；`vault decrypt-moment` / `vault recall-sync`；`archive pack` / `archive unpack`；`catalog` 的 `init`/`ingest`/`import`/`auto`/`site`/`gc-attachments` |
| `inject_ops` | `sql`、`selftest`、`key`、`resident`、`recall-guard`、`scan`、`adapt` |
| `process_control` | `engine`（`stop`/`start` 等）、`install`、`defender` |
| `manage_config` | `init`、`drafts`（无参默认 `list`，`list`/`reject` 归此类，与 engine `BotDrafts`/`BotReject` 一致）；**未知一级子命令也保守兜底归 `manage_config`**，绝不静默放行 |

另外 CLI 有几个**不管 `enabled` 是 true 还是 false 都生效的硬修复**：

1. `wxlink send` 在 engine 没跑、走本地直连时，不再写死 `allow = ["*"]`：它读 `bot-config.toml` 的 `allow`（支持备注名解析到 wxid），白名单为空或读不到配置一律拒绝发送；限流也读同一份 `rate-limit.toml`。
2. `wxlink send <目标> <文本> --dry-run` 只做目标解析与白名单核对，不注入、不发送、不占限流占位。
3. `rate-limit.toml` 热重读修复：以前 engine 运行中改 `rate-limit.toml`，状态页显示新值、真发消息仍用启动时的旧值；现在每次发送前按文件 `(长度, mtime)` 缓存重读，保存后立即对下一次发送生效。（`rate-limit.toml` 语法错误时按不限流跑并显示 `load_error` 是项目原有设计，未改动。）

### engine 协议 op（按 `client_origin` 判主体）

- `read_chat`：`sessions`、`read`、`read_media`、`recalls`、`watch_set`
- `read_contacts`：`search`（搜 `contact` 联系人/群）、`tables`、`contacts`、`moments`、`favorites`、`group_members`
- `export_data`：`backup`、`export_start`、`export_cancel`
- `send_message`：`send`（`dry_run=true` 豁免）、`bot_approve`
- `manage_config`：`bot_set`、`bot_mute`、`bot_test`、`bot_mood`、`bot_drafts`、`bot_reject`、`config_get`、`config_set`（另做放宽检测）、`profile_recall_set`、`bot_models`
- `change_policy`：`access_policy_set`
- `inject_ops`：`read_mode_set`
- `process_control`：`shutdown`
- **永不拦截也不写审计（`None`）**：`ping`、`status`、`bot_status`、`watch_status`、`export_status`、`profile_recall_get`、`engine_refresh`、`access_policy_get`。这些都是存活/状态轮询或策略自查接口，不拦它们是为了避免 GUI 每秒状态刷新在被禁用后刷爆审计日志，也避免连「看看当前权限是什么」都看不了。

engine 在 `dispatch_from`（主线程请求）和 `dispatch_read_only`（只读 worker 池）两条路径解析出 op 后统一检查，只读池里的操作同样绕不过。

### MCP 工具（`principal = mcp`，live 与纯离线一致）

声明的 46 个工具在 `crates/wxlink-mcp/src/access_gate.rs` 的穷尽测试表里有逐一断言，分布如下：

| 归属能力 | 工具（精确清单） |
|---|---|
| 永不拦截、永不隐藏（3） | `wx_status`、`wx_access_status`（权限自查，告诉你当前 MCP 各项能力是开是关、策略文件在哪、是不是坏了）、`wx_bot_status`（bot 状态只读自查，与 engine `bot_status` 归 `None` 一致） |
| `read_chat`（11） | `wx_read`、`wx_sessions`、`wx_watch_start`、`wx_watch_stop`、`wx_watch_status`、`wx_selftest_push`、`wx_vault_recalls`、`wx_catalog_conversations`、`wx_catalog_search`、`wx_catalog_timeline`、`wx_catalog_stats`（4 个 `wx_catalog_*` 全是只读检索，无导出落盘） |
| `read_contacts`（15） | `wx_search`（搜 `contact` 关键字，与 engine `Search` 一致）、`wx_contacts`、`wx_moments`、`wx_favorites`、`wx_group_members`、`wx_tables`、`wx_vault_moments`、`wx_vault_favorites`、`wx_vault_contacts`、`wx_vault_group_members`（4 个 `wx_vault_*` 都是只读查明文备份/快照库）、`wx_uia_status`、`wx_uia_conversations`、`wx_uia_messages`、`wx_uia_search`、`wx_uia_open`（只切桌面会话不发消息；engine 不管 UIA，无两层冲突） |
| `export_data`（4） | `wx_backup`、`wx_export_start`、`wx_export_status`、`wx_export_cancel`（注意 `wx_export_status` 在 MCP 层归 `export_data`，但准入放行审计对它豁免避免刷日志；engine 层 `export_status` op 归 `None`） |
| `send_message`（4） | `wx_send`（`dry_run=true` 豁免 access 门禁，仍过 `allow` 白名单）、`wx_uia_send`、`wx_uia_draft`（含清空草稿）、`wx_bot_approve` |
| `manage_config`（9） | `wx_config_get`、`wx_config_set`（另做放宽检测）、`wx_bot_start`、`wx_bot_stop`、`wx_bot_mute`、`wx_bot_mood`、`wx_bot_test`、`wx_bot_drafts`、`wx_bot_reject` |
| `change_policy` / `inject_ops` / `process_control`（MCP 工具表无对应工具） | 故意不提供改访问策略、直连 SQL/扫密钥或停机 engine 的 MCP 工具；这三项在 CLI 和 engine 管道层（含其它来源直连管道）生效 |
- **列表与调用双重拦截**：被禁的非豁免工具在 `tools/list` 里直接不出现（访问控制策略文件改动后，下一次 `tools/list` 就生效，无需重启 MCP）；客户端若拿旧清单硬调，`tools/call` 返回 `isError = true`，内容里 `code` 为 `access_denied`（或策略损坏时的 `access_policy_broken`），`message` 是带原因和修复路径的中文说明。
- 与 `enable_uia_write` 叠加：`wx_uia_send`/`wx_uia_draft` 必须同时满足 `[mcp].enable_uia_write = true` 且 `send_message` 未被访问控制禁用才可用，原 UIA 白名单唯一目标核验、限流和哈希审计一条没少。

### GUI

- 配置窗口左栏第 7 分类「**访问控制**」编辑的就是 `access-policy.toml`（不是 `bot-config.toml`，也不会触发 `bot-config` 的严格字段校验）。
- 可以开关总开关与审计、切换查看 `cli`/`mcp`/`gui`/`other` 四类主体的 8 项能力并勾选覆盖、清除某主体的显式覆盖恢复默认、保存前用「权限自检」选主体+能力预览放行/拒绝原因，并查看最近 20 条审计摘要。
- 在线（连 engine）时通过 `access_policy_get` / `access_policy_set` 读写；纯离线 / `--offline` / 未连 engine 时直接本地读写同一个小文件，都能用。
- 保存带 `base_rev` 乐观锁：如果文件被别的窗口或脚本改过，返回 `conflict = true` 且不覆盖，界面提示你「重新加载」。文件本身写坏时，GUI 提供「恢复默认模板到草稿」再保存修复。
- GUI 本地直接保存策略前也查一次 `gui.change_policy`（文件损坏除外，损坏时允许 GUI 修复）：所以如果你把 `gui.change_policy` 关掉，GUI 自己也不能再改策略，只能由本机用户用文本编辑器改回。

## `wx_config_set` / `config_set` 放宽与收窄怎么区分

只有 `save: true`（缺省即 `true`）真正落盘时，才检测下面这些「放宽」变更：

1. `allow` 从非 `"*"` 变成含 `"*"`；
2. `allow` 新增了原来没有的条目（新增 `"*"` 也会同时命中这条）；**减少条目或清空 `allow` 不算放宽**，属于收紧权限，有 `manage_config` 就允许；
3. `[mcp].enable_uia_write` 从 `false`（含没写）变成 `true`；
4. `draft_mode` 从 `true` 变成 `false`（含新文本里省略了 `draft_mode`，因为缺省值就是 `false`——所以改配置时保留原有开关字段最稳妥）；
5. `resident` 从 `false`（含没写）变成 `true`。

判定顺序：先查 `manage_config`（关了连普通配置也不给改、不给看），`save=false`（只校验文本不保存）到此为止；`save=true` 且有上面任一放宽时，再查 `change_policy`。因此默认配置下，AI 改 `reply_in_group` 这类普通字段照常可用，收窄 `allow` 也允许，但想把白名单改成 `["*"]` 会被 `access_denied` 拒绝，`bot-config.toml` 原文件一个字节都不会变。

## `access-policy.toml` 怎么写

最小配置（只开总开关、用默认规则——即 AI 不能改策略或放宽白名单，其它都允许）：

```toml
enabled = true
audit_enabled = true
```

自定义示例：

```toml
enabled = true
audit_enabled = true

[mcp]
send_message = false      # 禁止 AI 真发消息、批准草稿、用 UIA 发/写草稿（wx_send dry_run=true 仍可用）
export_data = false       # 禁止 AI 备份/导出/取消导出落盘
read_contacts = false     # 禁止 AI 拉通讯录、朋友圈、收藏、群成员列表（好友仍可按会话读消息）

[other]
export_data = false       # 未声明来源的脚本也不许导出落盘
```

未写出的键按上面的默认表补齐。`[cli]`、`[gui]`、`[other]` 同理可写任意 8 个键。

## 命令行用法（`wxlink access`）

```powershell
wxlink access status                 # 看策略路径/开关/损坏状态、4×8 生效权限表与最近审计
wxlink access status --json          # 同上，JSON 输出（含 effective 与 recent）
wxlink access check send --principal mcp    # 自检某主体某能力，放行退出码 0，拒绝退出码非 0
wxlink access enable                 # 开启访问控制总开关（写前查 cli 的 change_policy）
wxlink access disable                # 关闭访问控制总开关
wxlink access set mcp export_data off       # 把 mcp 的 export_data 设为 false（写前查 change_policy）
wxlink access audit --limit 20       # 看最近 20 条访问审计（--json 可输出 JSON）
```

`check` 的 `<capability>` 支持标准键名（`send_message` 等）和简写别名（`send`、`export`、`read`、`contacts`、`config`、`policy`、`inject`、`process`）。`set` 的主体写 `cli`/`mcp`/`gui`/`other`，开关写 `on`/`off`（也接受 `true`/`false`）。`wxlink access` 的写子命令会先检查 `cli.change_policy`：如果你把 CLI 自己的改策略权限也关了，它们会拒绝并提示用本机文本编辑器改文件，不会偷偷绕过。

## 策略文件写坏了会怎样（安全模式 + 不留修复死锁）

如果 `access-policy.toml` 存在但 TOML 语法错或字段不合法（`broken_error` 非空）：

- 为了防止「策略坏了就全线裸奔」，发送、导出、注入维护、进程控制、改策略这些**有副作用的能力一律拒绝**，错误码为 `access_policy_broken`（跟普通的 `access_denied` 区分开，方便排障）。
- 为了不把修复通道也堵死：只读能力（`read_chat`、`read_contacts`）、配置读写（`manage_config`）、**本机 `cli`/`gui` 的 `change_policy`** 临时放行——所以只读查询照常能用，`wx_config_set` 修 `bot-config` 照常能用，GUI 和本机 CLI/GUI 管道可以把一份合法的新策略写回去修好。`mcp`/`other` 的 `change_policy` 在损坏时仍然拒绝，AI 不能借修复之名改策略。
- 修复方式任选：① GUI「配置 → 访问控制」点「载入默认模板覆盖草稿」再保存；② 用文本编辑器直接改 `access-policy.toml`（覆盖前会自动有 `.bak` 的旧内容可参考，但注意 `.bak` 存的是上一份，若刚存坏的覆盖则 `.bak` 是坏文本，直接按模板重写最稳）；修好保存后下一次调用立即生效，无需重启。

## 审计记什么、什么时候记

每条审计是 `access-audit.jsonl` 里的一行 JSON，字段固定为：

- `ts`：本地时间 `YYYY-MM-DD HH:MM:SS`
- `principal`：`cli` / `mcp` / `gui` / `other`
- `capability`：8 项能力的键名（如 `send_message`、`change_policy`）
- `entry`：入口标识（如 `op:send`、`wx_send`、`cli:send`）
- `target`：只有目标 wxid 等短标识（截断到 128 字符），没有就空串
- `allowed`：布尔值；`code`：`ok` / `access_denied` / `access_policy_broken`

**绝不写进审计**：消息正文 `text`、搜索词 `query`/`keyword`、SQL 语句、整份 `bot-config` 或策略 TOML 原文。

写入时机（`audit_enabled = true` 时；`audit_enabled = false` 完全不写）：

- 被拒绝的请求一律记（方便查是谁被拦了）。
- 策略已启用（`enabled = true`）时，放行的非轮询请求也记一条准入审计（含义是「允许进入该操作」，不代表消息已经送达对方）。
- 策略未启用且请求放行时不记，避免日常开关开着不用时日志空转；纯状态轮询 op（`status` 等）和 `access_policy_get`/`wx_status`/`wx_access_status` 不记，避免 1 秒一次的轮询把日志刷满。
- 文件超过 8 MiB 时滚动一次到同目录 `access-audit.jsonl.1`（旧 `.1` 被替换，只保留一代滚动，防止磁盘无限增长）。读取最近 N 条时只看文件末尾最多 512 KiB，坏行自动跳过。

## 和其他安全开关是什么关系

- `bot-config.toml` 的 `allow`：管「消息允许发给谁」，发送链路硬检查，访问控制开关关掉它也照样查（包括修好的 `wxlink send` 直连）。
- `bot-config.toml` 的 `targets`：管「bot 监控哪些会话」；`admins`：管「聊天里谁能发斜杠管理指令」。三者管的不是一件事，别混。
- `[mcp].enable_uia_write`：MCP 外部 UIA 写工具的专属文件开关，默认关。访问控制不替代它，两者同时放行才放行。
- `draft_mode`：bot 回复先存草稿等人批；MCP/CLI 手动 `wx_send` 本来就不走 `draft_mode` 队列，手动发送受 `allow` + access `send_message` + 限流约束。
- `rate-limit.toml`：限流与静音时段，独立于访问控制；现在 `Service::send` 每次发送都会读最新配置（带 mtime 缓存）。
- `sqlguard`：只读 SQL 校验（禁写语句、禁 `SessionTable` 等），访问控制只在它外面决定「这类入口让不让你跑 SQL」。
