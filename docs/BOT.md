# wxlink-bot —— 自动回复守护进程

配置、草稿和心情状态的位置见[运行目录选择规则](engineering/development.md#首次初始化与目录选择m21起)。M21 起默认使用标准/便携运行根；需要旧查找规则时显式传 `--legacy-paths`。首次初始化生成的安全默认配置不含非空 targets/allow，bot 不会自动启动，须补齐配置并通过严格校验后手动开启。

> 一个常驻的 Rust 守护进程：盯住指定会话，按「精确/包含规则（可选）→ LLM → 兜底」生成回复。
>
> 项目**不内置任何关键词规则**，默认路径是 LLM -> 兜底；`keywords` / `contains` 仍可在配置里显式添加，作为确定性的短回复补充。
>
> 需要先审后发时打开 `draft_mode`：生成的回复进入待审批队列，不会直接发出去。

---

## 为什么是独立 crate

MCP 是给**外部 AI 客户端**用的协议层，那边有 agent 在决策。
自动回复是**我们自己的常驻服务**，逻辑是「收到消息 -> 组装上下文 -> 调模型 -> 发送」。

混在一起会出问题：

- MCP 是「客户端来问，我回答」；bot 是「一直跑着，有事自己做」
- bot 崩了不该连带 MCP 不可用

---

## 架构

```text
┌─────────────┐  callback   ┌──────────┐  mpsc   ┌──────────┐
│ 监视线程     │ ──────────> │ channel  │ ──────> │ 主线程    │
│ (spawn_watch)│             │          │         │ 匹配+发送 │
└─────────────┘             └──────────┘         └──────────┘
```

**为什么要过 channel**：`spawn_watch` 的回调跑在监视线程里，
而发送消息要注入微信（约 0.4 秒）。直接在回调里发会拖慢这一轮扫描，
拆开后监视和发送互不影响。

---

## 启动顺序（很容易踩的坑）

```text
engine 启动
  └─ 启动 bot（GUI 点「启动自动回复」/ wx_bot_start）
       └─ ★ 自动顺带启动监视线程（用配置里的 targets）
            └─ 消息进来 → 决策 → （live 才发）
```

**bot 的输入来自 engine 统一监视线程里的「bot 专属订阅」。** 早前的实现里这两件事是分开的：
`bot_set` 只建 bot 对象，监视线程要另外调 `watch_set` 才启动；后来为了修「bot 没输入源」又让 `bot_set` 直接覆盖全局 `watch.targets`——结果矫枉过正，变成 bot 与 MCP 推送互相抢同一个全局监控目标、互相把对方停掉。

现在 engine 内部用 `WatchHub`（订阅中心）管理：

- 底层仍然只有**一个**监视线程（不重复轮询微信）；
- 逻辑上分成多个互不覆盖的订阅：bot 用内部保留订阅名 `"bot"`，旧 `watch_set` 不带 `subscriber` 时操作 `"legacy"` 订阅，MCP 推送用 `"mcp:<实例id>"` 具名订阅；
- 底层实际盯的表 = **所有订阅 `targets` 的并集**，只在并集变化时才调整，且保留仍在监控表的游标（不重取 `MAX` 丢空窗消息）；
- 投递给 bot 处理的消息**只包含 bot 自己订阅的会话**（其它订阅会话只走界面消息广播，不喂给 bot）；
- MCP 停推送、断开连接、改自己的订阅都不会停掉或覆盖 bot 的输入源；`bot_status.source` 字段如实报告 bot 订阅实际被监控覆盖的情况（`watching` / `covered_targets` / `unresolved_tables`），让「bot 显示在跑但输入源没覆盖它」能一眼看出来。

---

```text
状态自查
```

```powershell
wxlink-ctl bot_status     # 看 live / draft_mode / dry_runs / drafted / sent
wxlink-ctl watch_status   # 必须是 {"running": true, "targets": [...]}
```

`dry_runs > 0` 而 `sent == 0` = **一切正常，只差没开 live**。
这个数不为 0 说明规则/模型都命中了，回复已经生成，只是被 dry-run 拦在发送前一步。
界面上会同时显示一条带「切换到 live」按钮的横幅。

开了 `draft_mode` 时同理看 `drafted > 0` / `drafts_pending > 0`：回复停在待审批队列里，
需要人工批准才会发送（见下文「草稿模式与人工审批」）。

---

## 安全设计

| 机制 | 说明 |
|---|---|
| **默认 DRY-RUN** | 必须显式 `--live` 才真发 |
| **草稿模式（先审后发）** | `draft_mode = true` 时只入队不发送，批准时才真正发送 |
| **白名单** | `allow` 为空直接拒绝启动；真发前每次从配置实时重读校验（审批发送时也会重查） |
| **统一真发内核与限流** | engine 内手动真发、bot live 真发、草稿批准真发统一走 `execute_send`（实时白名单 → 版本护栏 → 强制常驻复用预热 → `Service::send` 限流与发送），不再各写一套绕过彼此检查 |
| **启停持久化与单实例** | `bot_stop` 持久化 `enabled=false`，重启 engine 不会把手动停掉的 bot 自动拉回 live；engine bot 与独立 `wxlink-bot.exe` 通过跨进程命名互斥租约防止同时双跑重复回复（后到者报 `bot_runner_busy`） |
| **自身消息过滤** | 自己发的不触发回复；靠 bot 发送回声缓存区分「bot 刚发的」与「主人手动发的」，后者触发人工介入接管暂停；并按消息唯一 ID 去重防止重复事件触发二次回复 |
| **群聊默认不回** | `reply_in_group = false` |

---

## 配置

`bot-config.toml`：

```toml
targets = ["filehelper"]
allow = ["filehelper"]
reply_in_group = false
draft_mode = false                  # true = 生成的回复进待审批队列，不直接发送
fallback = "没听明白 你再说一遍？"   # 必须放在第一个表段之前

[llm]
enabled = true
base_url = "https://api.example.com/v1"
api_key = "sk-..."
model = "deepseek-v4.1-flash"

context_tokens = 150000   # 上下文硬上限，写大了会被夹回来
context_recent = 8        # 最近这么多条保原文
system_prompt = ""        # 留空 = 用内置「活人版预设」
```

- **决策顺序**：精确规则 -> 包含规则（可选）-> LLM（可选；开启 `[agent].enabled = true` 时启用原生 `tool_calls` 多步智能体循环）-> `fallback` / `fallbacks`。

### 现代化智能体模式（`[agent]`，默认关闭）

开启后机器人不再只是单轮聊天，而是可以在回复前主动查证时间/状态/记忆、检索当前会话历史、沉淀长期事实或查询当前群成员（全部零注入、严格绑定当前会话作用域、不提供发消息/改配置/执行命令等越权工具；遇到不支持 `tools` 的端点自动降级为纯对话）：

```toml
[agent]
enabled = true
max_steps = 4                 # 单轮最多推理/工具回合（1..=8）
max_tool_calls_per_turn = 6   # 单轮累计最多工具调用次数（1..=16）
allow_memory_write = true     # 允许 remember_fact 写入本会话长期记忆
allow_mood_adjust = true      # 允许 adjust_mood 随轮次微调心情（调过即跳过后台 MoodJudge）
allow_history_search = true   # 允许检索当前会话历史（绝不跨会话）
allow_group_info = true       # 群聊允许查询当前群成员
allow_moments = false         # 跨会话隐私，默认关闭
allow_favorites = false       # 跨会话隐私，默认关闭
tool_result_max_chars = 2000  # 单次工具返回截断上限（200..=8000）
```

**为什么这样设计**：

`fallback` 只在模型调不通（或未配置/超配额）时用，它是**硬编码静态文本**，不经过人设 ——
所以措辞要按人设语气写，否则模型故障时用户会看到一句风格完全不同的话。

---

## 会话级覆盖与人设（`[sessions."<发送目标>"]`）

全局配置是默认值。某个私聊/群聊需要不同的规则、兜底、人设或开关时，用会话表覆盖它。
键是**发送目标**（私聊 wxid / 群 wxid / `group_target`），没写的字段继承顶层：

```toml
[sessions."wxid_vip"]
draft_mode = false               # 全局开了草稿，这个会话仍可走 live/dry-run
system_prompt = "你是…"           # 整段覆盖全局；空串 = 回到内置活人设
persona_extra = "对 VIP 更耐心"    # 追加在全局 persona_extra 之后
ignore_senders = []              # 整表替换：清空全局忽略列表

[sessions."wxid_vip".keywords]
"在吗" = "在的"                  # 与全局 keywords 合并，同键会话胜出

[sessions."123@chatroom"]
reply_in_group = true
reply_in_group_only_at = true
group_cooldown_secs = 5
human_takeover_secs = 120

[sessions."123@chatroom".contains]
"帮我" = "好的"
```

| 字段 | 语义 |
|---|---|
| `draft_mode` / `reply_in_group` / `reply_in_group_only_at` / `reply_in_group_on_name` | 覆盖同名全局开关（显式 `false` 也生效） |
| `active_reply` / `ignore_at_all` | 覆盖 `[active_reply].enable`（按群开关主动插话）与 `ignore_at_all` |
| `group_cooldown_secs` / `human_takeover_secs` | 覆盖同名全局秒数（`0` 也生效） |
| `ignore_senders` | 整表替换；写 `[]` 表示该会话谁都不忽略 |
| `keywords` / `contains` | 与全局表合并，同键会话值胜出；没写的仍用全局规则 |
| `fallback` / `fallbacks` | 写了就覆盖全局兜底；只写 `fallback` 时该会话不再轮换全局 `fallbacks` |
| `system_prompt` / `persona_extra` | 需要顶层有 `[llm]`；按生效人设构建独立客户端，上下文身份清洗跟着人设走 |

- **按目标解析**：规则、兜底、人设、`draft_mode` 及群聊闸门都按发送目标取会话覆盖；`bot_test` / 试算面板输入目标会话即可看到该会话真正生效的规则与人设。
- **热重载**：`sessions` 改动随配置热加载重建，diff 列出 `会话覆盖: 新增/修改/移除 <目标>`。
- **校验**：会话里的空关键词、空回复、空 `fallbacks`、空会话键、拼错字段都会拒绝启动；没有 `[llm]` 却写会话人设也会拒绝。只给某个会话配规则也算“有规则”。
- **仍是全局的**：模型、接口、配额、上下文预算、`max_reply_chars` 不能按会话覆盖。
- **GUI**：配置表单暂不逐项编辑会话覆盖，但保存其它字段时原样保留 `[sessions.*]`；可在原始 TOML 文本里编辑。

---

## 草稿模式与人工审批

```toml
draft_mode = true
```

打开后，**即使 `live = true`，生成的回复也不会直接发送**，而是保存为待审批草稿：

- 决策事件 `action` 为 `drafted`（带 `target` / `reply` / `source` / `llm_ms`）；
- `bot_status` 里有 `drafted`（本次运行入队数）、`drafts_pending`（队列当前长度）、`draft_mode`；
- 队列文件 `bot-drafts.json` 默认与配置相邻，启用新运行目录后位于 `data/`。最多 200 条，超出丢弃最旧的；
- 独立 bot 和 engine 选择同一套目录和参数时共用队列。直接指定 `--config` 会使用配置旁的草稿文件。

**GUI 开关位置**：「配置 → 基础与白名单 → 会话与白名单」卡里的「草稿模式（先审后发…）」复选框对应顶层 `draft_mode`（默认未开，与后端一致）；勾选状态开启时卡片内会显示琥珀提示，顶栏自动回复菜单里也会出现「去关闭草稿模式」直达按钮。点「保存」即热重载生效，不用重启 bot/engine。顶栏菜单的「切换为 live / dry-run」只切 `live`，**不能**绕开 `draft_mode`；`[sessions."..."]` 里的 `draft_mode` 会话级覆盖优先于这里的全局开关。

![草稿模式：顶栏 draft（待审批）与待批计数、气泡「待审批 · LLM」标记](../shots/draft-mode.png)

审批通过 engine 完成（`--live` 只是开关，审批才是发送动作）：

| 入口 | 用法 |
|---|---|
| CLI | `wxlink drafts [list]` / `wxlink drafts approve <id>` / `wxlink drafts reject <id>`（加 `--json` 输出原始 JSON）|
| MCP | `wx_bot_drafts` / `wx_bot_approve {id}` / `wx_bot_reject {id}` |
| GUI 协议 | `bot_drafts` / `bot_approve {"draft_id": id}` / `bot_reject {"draft_id": id}`，见 [GUI-PROTOCOL.md](GUI-PROTOCOL.md) |

**审批发送不是绕过安全检查的后门，也不会重复发**：

- 批准前先原子认领：把草稿在磁盘上持久化标记为 `approving`（旁路文件锁保护跨进程读改写），其它并发批准请求立刻收到「正在审批发送中」错误，绝不会两个人同时点批准发出两条；
- 支持可选改字参数 `edited_text`（`wx_bot_approve { "id": 1, "edited_text": "改后的句子" }`；不传则发原回复），空字符串拒绝；
- 发送走统一 `execute_send`（实时重读 `allow` 白名单、版本护栏 `send_paused` 检查、强制常驻复用与限流）；
- **发送成功才删除草稿出队**，并广播带原消息 `msg_key` 的 `decision`（`action="replied"`）事件，所有打开的 GUI 气泡标签同步从「待审批」更新为已回复，同时把这一轮计入心情与长期记忆更新（旧实现只在 live 直发更新心情，导致默认开草稿时心情永远不更新）；
- 明确失败时退回 `pending` 并在 `last_error` 记失败原因可重试；如果进程在发送途中被杀/崩溃，重启时把残留 `approving` 恢复成 `pending` 但写入**「结果未知、可能已发出，请先核对微信记录」的警告**，由人核对后再决定，绝不无脑自动重发。
- 草稿列表额外给出 `newer_incoming_count`（草稿生成后对方又发了几条新消息）和 `stale` 过期提示（新消息 ≥3 条或草稿已超 10 分钟），防止把话题早已翻篇的草稿原样发出去。

---

## 配置校验（启动前全部拦下）

**原则：宁可启动失败，也不要静默失效。**

自动回复的配置错误，后果是"对人说了不该说的话"或者"该回的时候装死"——
两种都比启动报错严重得多。所以下面这些情况**一律拒绝启动**，
并指出**行号**和**原因**：

| 错误 | 后果（不拦的话） | 怎么报 |
|---|---|---|
| `fallback` 写在 `[段]` 之后 | 变成那个段里的键，**永不兜底** | 指出行号 + 提示移到首个段之前 |
| 字段名拼错（`reply_in_grup`）| 被 serde 静默忽略，设置无效 | 列出所有合法字段名 |
| 段名拼错（`[keyword]`）| 整个段被忽略 | 指出行号和合法段名 |
| 语法错误 | — | TOML 原生的行列提示 |
| 规则 / LLM / 兜底全都空 | 起来也不回任何消息 | 明确说明 |
| 空关键词 / 空回复 | 永不可达 / 发了等于没发 | 指出是哪一条 |
| 会话覆盖写错（空键 / 空规则 / 无 `[llm]` 却写人设等） | 该会话规则不生效或静默继承 | 指出 `sessions."<目标>"` 和原因 |
| `reply_in_group` 但没群目标 | 群消息永远不会被回复 | 指出矛盾 |

**多个问题会一次性全部列出**，不用改一个跑一次。

### 为什么 `fallback` 位置要专门检测

这是 TOML 的语义陷阱，serde 抓不到：

```toml
[llm]
enabled = true
fallback = "兜底"        # ← 以为是顶层，实际是 [llm] 的一个键！
```

结果：真正的顶层 `fallback` 是 `None` —— **永远不兜底**。
旧版本对此**完全不报错**，只在横幅里显示"兜底 无"，极易忽略。

（这个陷阱在还有 `[keywords]` 的时期更隐蔽：`fallback` 会变成一条
关键词规则，于是"消息里出现 fallback 这个词"时反而会回复"兜底"。）

现在由 `config_check` 模块在解析 TOML 之前做文本级扫描，直接拒绝启动。

### 限流配置同理

`rate-limit.toml` 字段拼错（比如 `min_interval_sec` 少个 `s`）时，
旧版本会**静默回退成不限流**，但 `wxlink ratelimit` 仍显示"已启用: true"。

现在：

- `wxlink ratelimit` 会打印醒目警告 + 完整原因
- bot 启动横幅也会警告
- 程序**仍然能跑**（解析失败按不限流处理），但绝不会让你误以为配好了

---

## 实测

```text
$ wxlink-bot --config bot-config.toml --live

=== wxlink-bot ===
模式:   LIVE（真的发送）
监控:   filehelper
白名单: filehelper
规则:   精确 0 / 包含 0 / 兜底 有

已加载 500 个联系人用于会话反查
监控已启动，等待消息... (Ctrl+C 退出)

--- 收到消息 ---
  来自: 1
  会话: message_3.db (Msg_9e20f478899dc29eb19741386f9343c8)
  类型: text | 内容: "ping"
  回复[兜底]: "pong"
  发送目标: filehelper
  已发送 seq=Some(62567)
```

开启 `draft_mode` 后，同样的消息输出会变成 `回复[...] + 发送目标 + [DRAFT] 待审批草稿 #1`，
不会出现在微信聊天记录里。

数据库里能看到实际落库：

```text
[1794304245] 我: ping
[1794304247] 我: pong      ← bot 自动回复，间隔 2 毫秒
```

---

## 调试过程中踩的三个坑

### 1. sender_id 不是 wxid

第一版直接用 `msg.sender_id` 当发送目标，结果：

```text
跳过：1 不在白名单 ["filehelper"] 里
```

`sender_id` 是微信**内部发送者序号**，filehelper 里恒为 `"1"`（表示"我"）。
真实的会话 id 只能从消息表名反查：`Msg_<md5(username)>` -> `ReverseMap`。

### 2. Service 白名单没注入

```rust
let svc = Service::new(Config::default());   // allow = 空 = 拒绝一切
```

`Config::default()` 的 `allow` 是空集合，而空集合 = 拒绝发送（有意的安全默认）。
改成 `Config::default().with_allow(allow.clone())`。

### 3. 限流配太严会卡住正常回复

`min_interval_secs = 3` 时：我手动发 `ping`，bot 要在 3 秒内回 `pong`，
但被限流挡住 —— **因为手动那条也占了一次配额**。

```text
发送失败: 发送被限流（min_interval）：距上条消息仅 1.4 秒，要求至少间隔 3.0 秒
```

这不是 bug，是配置选择问题。自动回复场景建议 `1~2 秒`，
留出容错空间。3 秒以上适合"人不在时兜底"，不适合实时对话。

---

## 已知限制

| 限制 | 说明 |
|---|---|
| **限流配置不热加载** | 改 `rate-limit.toml` 仍需重启（bot 配置可以热加载）|
| **只处理文本** | 图片/语音/文件不转写、不识别，直接跳过 |
| **群聊默认不回** | 要显式开 `reply_in_group`；可用 `reply_in_group_only_at` / `reply_in_group_on_name` 限定只响应 @、点名或引用 |
| **长对话会压缩** | 超过上下文 token 预算后，老消息会被截短或折叠（见 [上下文管理](CONTEXT-WINDOW.md)）|
| **反查表启动时建一次** | 新增好友后要重启才能反查到 |

> `bot-config.toml` 支持热加载（见下文），改完保存即生效；
> `rate-limit.toml` 仍是启动时读取，需要重启。

---

## 配置热加载

改 `bot-config.toml` 保存后**立即生效**，不用重启。

```text
[热重载] ✓ 配置已生效:
    - 规则: 精确 2->3 / 包含 0->0 / 兜底 有->有
```

### 能热替换什么

| 配置 | 生效方式 |
|---|---|
| `keywords` / `contains` / `fallback` / `fallbacks` | 规则集整体重建，下一条消息就用新规则 |
| `allow` | 重建 Service，白名单立即生效 |
| `draft_mode` | 直接替换，下一条消息起进入待审批队列 |
| `sessions`（含各会话的规则 / 兜底 / 人设 / 开关） | 重建 Responder 与闸门判断，diff 点名新增/修改/移除的目标会话 |
| `reply_in_group` / `reply_in_group_only_at` / `reply_in_group_on_name` / `group_target` / `group_cooldown_secs` / `human_takeover_secs` / `ignore_senders` | 直接替换 |
| `targets` | 只更新 `WatchHub` 里的 bot 订阅；若与其它订阅并集有变化才增量调整底层监控，**保留原表游标不丢空窗消息**；bot 未运行时改 `targets` 不会擅自拉起监控 |

> 配置保存后通过 GUI / `config_set` 立即生效时，会同步更新内部 `ConfigWatcher` 的文件指纹基线（`ack`），
> 不会在随后 500ms 轮询里重复热重载第二次（旧实现保存一次配置会触发两次重载，把 bot 的只读快照后端重建两遍导致缓存全冷）。
> `resident` 常驻开关属于宿主设置，单独随配置应用，不会被 bot 规则 `validate()` 失败连带卡住不生效。

### 配错了怎么办

**bot 不会停。** 打印完整错误后继续用旧配置运行：

```text
[热重载] ✗ 配置有错，继续用旧配置运行:
    配置有问题：
      1. 一条规则都没有（keywords / contains / fallback 全空）
```

理由：你改配置时可能会保存中间状态（比如引号还没配对）。
这时候停掉服务，等于"改配置"这个动作本身导致自动回复中断 ——
那比用旧配置继续跑糟糕得多。

### 为什么不用文件系统通知

监听 inotify / ReadDirectoryChangesW 看起来更优雅，但：

- 只支持单文件，配置一旦拆成多文件就要改架构
- 事件语义在不同编辑器下不一致（有的先删后建，有的原子重命名）
- 增加一个线程和一套生命周期管理

现在是主循环每轮（500ms）`stat` 一次 + 读文件算哈希，实测开销 <0.1ms。
够用，且没有额外线程。

### mtime 不可靠（实测数据）

**Windows 上只靠 mtime 会漏掉一半的变化。** 实测连续写同一文件 10 次：

```text
不同长度交替写：mtime 只变 5 次
同长度覆盖写：  mtime 只变 3 次
```

这是因为 NTFS 时间戳是延迟刷新的。

所以指纹是三层：**mtime + 文件长度 + 内容哈希（FNV-1a）**。
配置文件通常几 KB，读一次算哈希的开销可忽略。

没有这一层，症状是"改了配置 bot 没反应、也不报错，只能重启"—— 
而热加载的**全部意义**就是避免这种情况。

---

## 接入 LLM（智能回复）

纯规则到顶了：理解不了上下文，所有未知输入都撞同一句兜底。
接上模型之后才谈得上"乐于助人"。

### 配置

```toml
targets = ["wxid_xxx"]
allow = ["wxid_xxx"]

# 兜底：LLM 挂了时才用这个
fallback = "唔…小鲸鱼这边海水有点浑，你再说一遍？🐳"

[llm]
enabled = true
base_url = "http://127.0.0.1:3000/v1"
api_key = "${WXLINK_LLM_KEY}"      # 从环境变量读，配置文件可以公开
model = "deepseek-v4.1-flash"
max_tokens = 300
temperature = 0.85
timeout_secs = 30
context_tokens = 150000             # 上下文 token 硬上限（唯一的长度开关）
context_recent = 8                  # 最近几条保原文
system_prompt = ""                  # 留空 = 用内置「活人版预设」，见 PERSONA.md
```

**`api_key` 支持 `${环境变量名}` 语法** —— 避免密钥跟着配置被提交/截图。

### ⚠️ 引用了环境变量就必须真的设置它

这是**最容易踩、最难查**的一个坑：

```toml
[llm]
enabled = true
api_key = "${WXLINK_LLM_KEY}"    # ← 这行只是"引用"，不是"设置"
```

如果 `WXLINK_LLM_KEY` 这个环境变量**从来没设过**，会发生：

1. `build_client` 解析 key 失败，LLM 被**静默**关掉
2. bot 照常启动，一切看起来正常
3. **每条消息都走兜底回复**

界面上配置编辑器还写着「LLM 已启用」，你收到的却是
「唔…这个我不太确定诶」—— 只会以为模型笨，不会想到根本没发请求。

那行警告打印在 bot 启动时的 stdout 上，而 engine 是后台进程，
**没有控制台窗口，没人看得见**。

**现在有两道防线：**

| 防线 | 行为 |
|---|---|
| 启动校验 | 环境变量没设 → **拒绝启动**，错误信息指出是哪个变量 |
| 界面横幅 | `bot_status.llm_disabled_reason` 非空 → 顶栏红字警告 |

设置方法（**必须用 `setx` 持久化**，`$env:` 只对当前窗口有效）：

```powershell
setx WXLINK_LLM_KEY "sk-..."
# 或者用户级：
[Environment]::SetEnvironmentVariable("WXLINK_LLM_KEY", "sk-...", "User")
```

> **改完要重启 engine** —— 进程只有在启动时读一次环境变量，
> 已经跑着的进程拿不到新值。

**自查**：`wxlink-ctl bot_status` 看 `llm_enabled`。
`true` 才是真的在调模型；`false` + `llm_disabled_reason` 有值 = 坏了。

### 验证链路（不碰微信）

```powershell
$env:WXLINK_LLM_KEY = "sk-..."
.\wxlink-bot.exe --config bot-config.toml --test-llm "帮我看看这个报错"
```

```text
=== LLM 链路测试（不发微信消息）===
输入: "帮我看看这个报错"
来源: LLM
耗时: 1905 ms
回复: 这个报错信息太笼统了，能贴一下完整的报错行吗？
```

这个开关不需要别人给你发消息，也不发送任何东西，
能立刻确认端点、key、人设是否都对。

### 回复的决策顺序

```text
精确规则 -> 包含规则（可选）-> LLM（可选）-> 兜底（fallback / fallbacks 轮换）
```

**项目不再内置关键词规则**，所以默认路径就是 LLM -> 兜底；显式配置了
`keywords` / `contains` 时先走规则。启用 LLM 时，包含规则只对不超过 12 字的短消息生效。

#### 为什么不再内置规则

原来有一批内置规则（「在吗」→「在的～」等），目的是 0 延迟 + 0 token。
但代价是：

| 问题 | 说明 |
|---|---|
| **规则不走人设** | 硬编码文本，不经过 `persona.rs`，也不带心情。模型回复时是当前人设语气，碰巧命中规则就跳出一句死文本，风格断裂 |
| **规则不会自我修正** | 对方说「我难受」，规则可能回「行」；模型能看出语境 |
| **维护成本** | 换一次人设要同步改一堆规则，漏一个就是 bug（实际漏过一次） |

所以不再内置任何规则，默认全交给 LLM：每条多约 1.5 秒和一点 token，换一致的语气和真正的理解。

**确实需要确定性时**（比如健康检查应答）仍然可以显式配置 `[keywords]` / `[contains]`：

```toml
[keywords]
"ping" = "pong"
```

它们会优先生效，但需要你自己维护语气一致性。

#### 双气泡分隔符 `||` 的处理

原版 LangBot 插件支持用 `||` 把一句话拆成两条消息发出去。
**wxlink 没这个能力** —— 一条 `send` 就是一条消息。

所以两处都处理了：

| 位置 | 做法 |
|---|---|
| 人设 | 明确禁止用双竖线、全角双竖线、换行拆分 |
| `clean_reply` | 兜底把双竖线换成空格（`？` + 双竖线 + `谢啥` → `？ 谢啥`）|

有测试 `strips_double_bubble_separator` 和
`persona_does_not_teach_double_bubble_syntax` 守着。

### 包含规则的历史教训（为什么默认不内置规则）

`contains` 现在仍是可选能力，但这一节留作记录 —— 它解释了**为什么默认不该内置规则**。

实测配了一条 `"帮我" = "没问题，交给我～具体要我做什么？"`，然后收到：

```text
帮我看看这个报错怎么办：error: cannot find value in scope
```

结果被那条泛规则截获，回了一句"具体要我做什么"——
**用户已经把问题说清楚了，这个回复非常敷衍。**

包含匹配的弱点：**关键词越短，越容易误伤长消息**，
而长消息恰恰最需要理解、最该交给模型。

当时的缓解办法是「启用 LLM 时 ≤12 字才走包含规则」—— 这缓解了误伤，
但没解决根本问题，所以默认不再内置规则；只有你显式配置 `contains` 时才会走这条路径。

> 启发：当你需要给一条规则加「只在什么情况下生效」的补丁时，
> 说明这条规则本身就是错的。

### 模型失败怎么办

按结构化失败类型分类处理，而不是所有错误混成一句兜底：

```text
401/403 密钥/权限错 -> 熔断模型调用并在 llm_disabled_reason 显示原因（配置重载后可恢复），不每条白等超时
429 限流            -> 尊重 Retry-After（短等待可取消退避后重试一次，长等待进冷却窗口并立即降级，不硬冲）
5xx/网络超时        -> 最多原地退避重试 1 次（退避可被取消立即打断），仍失败记短冷却防雪崩
上下文超长          -> 自动缩小历史预算重新组装上下文重试 1 次，再失败才降级
其它失败/降级       -> 用 fallback（若配置了）或保持沉默（若未配置）；decision/bot_test 里带 failure 原因
```

bot 是常驻服务，一次网络抖动不该让它沉默一整天，也**不该把静态兜底冒充成模型原话**：凡是模型没成功走到 `fallback` 的决策，事件和试算结果都会带上结构化 `failure`（`kind` + 脱敏中文 `message`），`tracing` 日志也会记录原因（不再用后台进程没人看得见的 `println!` 吞掉）。心情判断与主回复共用同一个 `LlmRunner` 配额与错误分类管线（详见 [LLM 配额](LLM-QUOTA.md)——含模型费用精确计费、三种计费模式（包月订阅现金记 0，不做本地套餐窗口额度管理）与拉取端点模型目录、账户余额查询）。

### 上下文

**这部分已经单独拆文档了：[上下文管理](CONTEXT-WINDOW.md) 和 [人设与心情](PERSONA.md)。**

一句话：**硬上限按 token 预算收口（`context_tokens`，上限 15 万）；超预算先裁记忆/压折旧历史，绝不动尾部格式铁律；连发消息攒成一批只回一次、上一轮 bot 回复保留在背景里；每条群消息带发言人名字；私聊与群记忆物理隔离；真发成功（含草稿批准发出）后自动更新心情和长期记忆。**

原来只有 `history_turns`（带几轮），但「轮」不是长度单位 ——
1 条贴满日志的消息就能把 prompt 顶到几十万 token。
`history_turns` 已不再生效（老配置里残留的该字段会被兼容忽略、不影响解析），现在用 `context_tokens` 控制长度预算。

人设也换了：默认是移植过来的「活人版预设」（`crates/wxlink-assistant/src/persona.rs`），
`system_prompt` 留空即生效。

### 关于端点兼容性

实测这个端点的两个非标准要求（代码里已固定处理，换标准端点也能用）：

1. **必须流式**：非流式返回 `Non-stream chat request is currently not supported`
2. **第一条必须是 system**：否则返回 `first message is not system prompt`

所以客户端固定用 `stream: true` 且 system 永远排第一。

### 为什么自己写 HTTP 客户端

`reqwest` 默认带 tokio，二进制从 1.3MB 涨到 5MB+；
`ureq` 也要拖一整套 TLS 栈。

`crates/wxlink-ai/src/http.rs` 是自包含的轻量传输层（零额外 TLS 依赖体积）：

- **`https://` 走 Windows 原生 WinHTTP / Schannel**（系统根证书校验、系统代理、自动解压 chunked），**支持 HTTPS**（旧文档写「不支持 https」已过时）；
- **`http://`** 走轻量 `TcpStream`（供本机回环调试或内网兼容端点；非回环明文 `http://` 会发出「API key 与对话内容未加密」告警，不会静默降级 https 为 http）。

模型接口层（`wxlink-ai::model::ChatModel`）统一支持流式 SSE 聚合、非流式 JSON 回退、端点非流式拒绝时自动切回 `stream:true`、参数被拒时的有限自适应（如 `max_completion_tokens` / 省略不支持的 `temperature` / JSON mode 降级），并解析 `usage` 与结构化错误。同步 WinHTTP 句柄只在所属工作线程内关闭，不做跨线程 `WinHttpCloseHandle` 取消（遵守微软 WinHTTP 同步句柄安全约束）；取消与旧请求作废由 `CancelFlag` 与任务代次号保证。

---

## 双账号实测（必读）

**用 filehelper 单账号测试不足以验证自动回复。**

多账号实测暴露了 4 个单账号测不出来的 bug，其中两个会导致 bot 完全不可用或死循环。
原实测记录已从仓库清理，这里只保留可复用的结论：

| Bug | 后果 | 单账号能否发现 |
|---|---|---|
| ReverseMap 只加载 500/8035 个联系人 | bot 收到消息但回不出去 | ❌ 恰好命中前 500 才没暴露 |
| TOML 里 `fallback` 位置错 | 模型失败时静默不回 | ⚠️ 能，但容易忽略 |
| bot 回复自己的消息 | **无限自问自答** | ⚠️ 能，但限流会掩盖 |
| `read` 发送者名称解析错 | 只影响显示 | ❌ |

**以后做自动回复相关功能，必须双账号验证。**

---

## 怎么跑

```powershell
# 1) 看有哪些活跃会话
.\target\release\wxlink.exe sessions

# 2) 改 bot-config.toml，把 targets 填进去

# 3) 先 dry-run 确认回复生成对不对
.\target\release\wxlink-bot.exe --config bot-config.toml

# 4) 想先审后发就在配置里打开 draft_mode = true，批准时用：
.\target\release\wxlink.exe drafts list
.\target\release\wxlink.exe drafts approve <id>

# 5) 确认无误后关掉 draft_mode 再开 live
.\target\release\wxlink-bot.exe --config bot-config.toml --live
```

**强烈建议先跑 dry-run 或用 `draft_mode`**。配置写错的话，live 模式会立刻把错误内容发出去，收不回来。

---

## 接 AI 的方式

bot 内置 LLM 接入（上面 `[llm]` 段）；也可以让外部 agent 决策：

| 方式 | 说明 |
|---|---|
| **bot 内部调 LLM API** | 已内置；也支持把回复存入待审批队列等人工批准 |
| **bot 只发通知，外部 agent 处理** | 用 MCP 的 `notifications/message`，agent 决策后调 `wx_send` |

后者更灵活（agent 能看到更多上下文、能用工具），
而且把「生成内容」和「发消息」解耦了。
参考 [MCP 推送](PUSH.md)。


---

## 现代化 LLM 回复能力（参考 QQ 机器人生态）

下面这批能力的设计参考了 GitHub 上几个主流开源机器人的公开实现：
[AstrBot](https://github.com/AstrBotDevs/AstrBot)（`segmented_reply` 分段回复、`active_reply` 概率主动回复、
`wake_prefix` 唤醒前缀、`ignore_at_all`、内容安全过滤、`/sid` 与 `/persona` 指令、`follow_up_mode` 插话模式、
上下文与模型治理）、[LangBot](https://github.com/langbot-app/LangBot)（多模型回退与容灾、配额/用量可观测、
黑白名单与限流）、[MaiBot](https://github.com/Mai-with-u/MaiBot)（「看气氛说话」的兴趣话题概率插话、拟人打字节奏、
长期记忆与心情状态）。结合 wxlink 自身的只读快照与状态机架构落地，**没有照搬会导致微信刷屏或崩溃的做法**。

**wxlink 发送边界（不变的红线）**：wxlink 当前 `send` 只发送纯文本，**不主动发图片/贴纸、不发语音、不改引用消息卡片**。
微信内置文字表情（如 `[微笑]`）若出现在文本里按原样保留；模型若输出 `（发了一张图片）` 等占位符仍会被清洗剥掉。
**但图片输入（看懂对方发来的图片）现已支持**：开启 `[multimodal]` 后 bot 能读图回答（见下文「多模态图片理解」）。
群聊里没被 @ 的消息本来就在只读快照历史里，作为背景上下文自然带给模型（无需像 AstrBot `group_icl` 那样另养一份群聊缓存）。

### 完整决策与触发顺序

```text
收到入站消息（bot running）
  → 自身回声去重 / 人工接管检测 / 去重 seen_keys
  → 斜杠指令？（本地立即执行，不进连发合并、不调模型；仍强制过 allow 白名单）
  → 入站屏蔽词（safety.input_block_words）→ 命中即沉默跳过
  → 配置门禁（ignore_senders → 群开关 reply_in_group → 仅@与点名规则(含 ignore_at_all) → allow 白名单）
  → 唤醒前缀门禁（wake_prefixes：带前缀 / 命中本地规则放行；送入模型前剥掉前缀）
  → 运行时门禁（手动静音 / 人工接管暂停 / 群冷却 group_cooldown_secs）
  → 连发合并窗口（约 1.5s，最长 4s；steer 模式下模型在飞时来新消息会打断并合并）
  → 读一次只读快照历史 + /new 短期上下文游标过滤 → 构建上下文（应用人设预设与分段提示词）
  → 精确规则 keywords → 正则规则 regex → 包含规则 contains（本地规则命中不调模型）
  → 主动插话判定（仅 reply_in_group_only_at=false 的群里未 @/点名/引用且开启 [active_reply] 时：主动冷却 → 小时上限 → 概率/兴趣概率掷骰；reply_in_group_only_at=true 时未 @ 消息已在前面的配置门禁跳过）
  → LLM 主模型（<think> 思考链剥离 + 分段/单条清洗）→ 主模型失败自动切换 [[llm.fallback_models]] 链
  → 全部模型不可用时的兜底 fallback / fallbacks → 出站安全过滤 [safety] → Live / Draft / DryRun 投递
```

### 配置示例（可直接抄进 `bot-config.toml` 对应位置）

注意 `fallback` 等顶层键仍必须写在第一个 `[段]` **之前**；`[[llm.fallback_models]]` 属于 `[llm]` 子表，
要放在 `[llm]` 的参数之后、下一个其它段（如 `[personas."xx"]`）之前。

```toml
# ─── 顶层键（放在第一个 [段] 之前）───
admins = ["wxid_owner"]          # 管理员 wxid；空列表 = 关闭所有远程管理写指令
command_prefix = "/"             # 指令前缀（默认 /；写 "" 关闭斜杠指令）
wake_prefixes = ["ai", "问："]    # 唤醒前缀；空 = 不要求前缀。精确/包含/正则规则与指令不受前缀限制
ignore_at_all = true             # @所有人 不算 @我（仅影响 only-at / 点名触发判定）
follow_up_mode = "queue"         # queue=生成中来新消息排队（默认）；steer=取消当前生成并入新消息重算
inject_mode = "standard"         # standard=LoadLibrary（默认）；reflective=反射手工映射（不进模块表；环境变量 WXLINK_INJECT_MODE 优先）
persona = "元气搭档"             # 默认人设预设名（指向 [personas."元气搭档"]），可不写

[llm]
enabled = true
base_url = "https://api.deepseek.com/v1"
api_key = "${DEEPSEEK_API_KEY}"
model = "deepseek-chat"
system_prompt = ""
max_tokens = 300
temperature = 0.85
top_p = 0.9                      # 可选：核采样（0~1），不支持该参数的端点被 400 拒绝时自动剥离重试
presence_penalty = 0.2           # 可选：话题重复惩罚（-2~2），同样支持被拒自动剥离
timeout_secs = 25
context_tokens = 150000
context_recent = 8
max_reply_chars = 500            # 分段开启时约束「每个气泡」字数；未开分段时约束整条

# 备选模型链：主模型超时/429/网络/5xx/鉴权失败时按顺序自动切换；每个备选独立熔断冷却、共享同一 quota
[[llm.fallback_models]]
model = "deepseek-reasoner"       # 只写 model = 继承主 base_url / api_key / timeout_secs
timeout_secs = 45

[[llm.fallback_models]]
model = "qwen-plus"
base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
api_key = "${QWEN_API_KEY}"

[active_reply]                   # 主动插话（看气氛说话）：只对群里未 @/点名/引用的普通聊天生效
enable = false                   # 开启后把 reply_in_group_only_at=false 的「逢话必回」改为按概率接话；reply_in_group_only_at=true 时未 @ 消息仍在前置门禁跳过、本功能不触发
probability = 0.15               # 普通话题基础概率（0~1）
interest_keywords = ["摸鱼", "干饭", "露营"]
interest_probability = 0.45      # 命中任一兴趣词时的概率
cooldown_secs = 45               # 两次主动插话最小间隔（秒），独立于 group_cooldown_secs
hourly_limit = 10                # 滚动一小时最多主动插话次数（0 = 禁止主动插话）
# 会话级可用 [sessions."123@chatroom"] active_reply = false 单独关闭某个群

[segmented_reply]                # 分段回复（拟人多气泡）
enable = false                   # 默认关：保持单气泡与内置人设「绝不拆气泡」铁律
split_words = ["||", "｜｜"]      # 气泡分隔词；也可加 "\n"。不能为空列表或含空串
only_llm = true                  # true=只对模型回复分段；false=规则/兜底也按分隔词拆（指令始终不拆）
max_segments = 3                 # 最多几个气泡（1~5），超出部分并入最后一段，不丢字也不刷屏
min_chars = 2                    # 短于该字数的碎片并入相邻段，避免单独发一个「哈」（但「？」类短气泡可保留）
max_split_chars = 200            # 整条超过该字数时不分段直接整发（50~2000），防止长代码被切碎
interval_mode = "random"         # random=区间内随机；length=按该段字数占比在区间内取值
interval_ms_min = 400
interval_ms_max = 1200

[personas."元气搭档"]            # 可命名预设；system_prompt 留空 = 基于内置「阿宁」原创人设再加 persona_extra
system_prompt = ""
persona_extra = "说话更有活力一点，爱接梗"

[personas."严谨助手"]
system_prompt = "你是严谨简洁的技术顾问，回答准确、直接给结论。"
persona_extra = ""

[regex]                          # 正则规则表：键为正则表达式，值为回复模板。优先级在精确之后、包含之前
'^(\d+)点开会$' = "{{sender}}，记下 {{1}} 点的会啦"
"^(在吗|在不在)$" = "{{sender}}，我在，{{time}}"

[safety]                         # 内容安全过滤：空词会在 validate 直接拒绝（防止误屏蔽全部消息）
input_block_words = ["不碰的话题"]   # 入站消息含任一屏蔽词（忽略大小写）直接沉默
output_block_words = ["违禁词甲"]    # 候选回复含任一拦截词则拦截，不发也不入草稿，记 skipped
output_block_regex = ["密码是\\s*\\d+"]  # 候选回复命中正则拦截（启动/保存时预编译校验正则合法性）
```

### 会话内斜杠指令（不消耗模型配额）

所有指令回复的来源码都是 `command`，并走与规则回复完全相同的投递管道（`draft_mode` / `live` / dry-run 均生效）。
**任何指令都不能绕过 `allow` 发送白名单**：目标不在 `allow` 里时一律不发，只记本地 skipped 日志。

| 指令（支持中文别名） | 谁能用 | 作用 |
|---|---|---|
| `/help`（`/帮助`） | 所有人 | 列出指令帮助（非管理员不展示管理写指令用法） |
| `/sid`（`/id`） | 所有人 | 显示会话 ID、投递目标、发送者 wxid、是否管理员，方便配置 `targets`/`allow`/`admins` |
| `/status`（`/状态`） | 所有人 | 本地状态：运行模式、当前模型、人设、上下文占用、心情值与基调、记忆条数与本轮计数 |
| `/new`（`/reset`、`/重置`） | 私聊所有人；群内仅 `admins` | 开启新话题：清空短期上下文游标并取消在飞模型生成；**保留长期记忆、心情与微信聊天记录** |
| `/persona` / `/persona <名字>`（`/人设`） | 所有人 | 查看预设或切换本会话人设预设（`default` / `默认` 恢复配置默认），只影响本会话 |
| `/model` / `/model <序号或名称>`（`/模型`） | 查看所有人；切换仅 `admins` | 查看模型；切换仅限 `[llm].model` + `fallback_models` 内列出的模型（防误刷高价模型），`default` 恢复 |
| `/memory`（`/记忆`） | 所有人 | 查看当前会话长期记忆（只读当前作用域；群聊只读 `group:<room>`，**绝不泄露任何私聊记忆**） |
| `/memory add <内容>` / `/memory del <序号>` | 仅 `admins` | 添加（≥4 字）或按 `/memory` 显示的 1-based 序号删除长期记忆 |

群里非管理员发**未知** `/xxx` 指令会**静默忽略**（防止群友讨论代码命令行或发斜杠表情时 bot 刷屏插嘴）；
私聊或群管理员发未知指令会提示「发 `/help` 查看」。

### 几条容易踩坑的实现细节（为什么这样写）

- **多气泡不在 engine 主线程 sleep**：`execute_send` 跑在 engine 主循环泵里，若照 AstrBot 协程写法在主线程
  `sleep(1s)` 发第二条会卡住 GUI 的 `status`/`read`/`ping`。wxlink 把间隔放在 `SessionManager` 的 50ms Tick 定时器里，
  每个气泡独立走一次 `execute_send`（白名单/护栏/限流逐条生效），分段未发完前其他批次不会插队，用户点停止立即取消剩余气泡。
- **`<think>` 与 `||` 清洗顺序**：先剥 `<think>` / `<thinking>`（含未闭合的思考草稿），再用内部纯 ASCII 哨兵保护分段符后
  复用 `clean_reply_with_limit`，最后逐气泡清洗；纯标点反应气泡（如单独一个 `？`）在分段里会保留而不会被 `is_alphanumeric` 判空吞掉。
- **指令排队的投递槽**：若前一条回复或分段链还在投递中，新到的指令**立即执行本地逻辑**（如改记忆/改预设/读状态），
  但确认文字会排进该会话 `pending_immediate` 队列等投递槽空出来再按序发出，绝不覆盖在飞 `active_delivery`。
- **模板变量**：`[regex]` 支持 `{{match}}`（整段命中）、`{{1}}`~`{{9}}`（捕获组）、`{{sender}}`（对方昵称）、`{{time}}`（HH:MM）、
  `{{text}}`（原文）、`{{target}}`（投递目标）；`keywords` / `contains` / `fallback` 也支持 `{{sender}}` / `{{text}}` / `{{time}}` / `{{target}}`。
  写错名字的 `{{xxx}}` 会原样保留，方便在 dry-run 或草稿里一眼看出拼错，不会静默变成空白。
- **草稿分段边界持久化**：多气泡草稿在 `bot-drafts.json` 里额外保存 `segments` 数组记录精确气泡边界（`skip_serializing_if` 保证单段/旧草稿 JSON 完全不变）。
  未改字批准时**优先按草稿自己的 `segments` 发**（不受中途改 `segmented_reply` 配置影响，也不会把含换行的规则草稿在 `only_llm = true` 时误拆成多条）；用户填了 `edited_text` 改字时才按当前分隔词和换行重新拆分改后文本。

---

### 多模态图片理解（`[multimodal]`）——让 bot 真正看懂图片

之前版本收到图片消息只会回「非文本消息（image）」跳过，模型上下文里也只有「（发了一张图片）」占位文字。
开启多模态后，bot 会把对方发来的图片像素真正发给支持视觉的模型：

```toml
[multimodal]
enable = true                  # 默认 false：显式开启才启用（图片 token 较贵，且需要视觉模型）
trigger_on_image = true        # true=对方直接发图片且过门禁时触发回复；false=发图本身不回、只作背景供追问
max_images_per_turn = 2        # 每轮最多附几张图片像素（1~4，默认 2，防连发一堆图烧 token）
max_image_edge = 1280          # 图片最长边像素上限（256~4096），超出等比缩小，小图不放大
jpeg_quality = 80              # JPEG 重编码质量（50~95）
include_recent_images = false  # 本轮新图不足上限时是否顺带最近背景里的图（默认 false，防翻旧图费钱）
image_only_prompt = ""         # 对方只发图没配文字时的附加提示（≤200 字；空 = 默认看图回应提示）
vision_fallback_text_only = true # 模型返回 400 不支持图片输入时，自动剥离图片降级纯文本再试一次
```

**推荐使用姿势（省钱且不打扰）**：

- 只想在**别人 @ 你并配图提问、或私聊你发图提问**时看图：保持 `enable = true, trigger_on_image = true`（群聊 `reply_in_group_only_at = true` 时，群里光发图没 @ 你依然不会触发，只有带 @ 的图片才触发！）。
- 想实现「对方先发一张图，隔几秒打字问『这是啥』」但平时不想逢图必回：设 `trigger_on_image = false` 和 `include_recent_images = true`——发图瞬间 bot 保持安静，随后的文字追问会把刚发的那张图一起带给模型。命中本地关键词/正则规则时**直接秒回不读图**，不会浪费图片流量。

**底层链路与安全边界（全部只读，零注入红线不破）**：

1. **门禁永远在前**：图片消息先过 `allow` 白名单、`reply_in_group` / `only_at`、`ignore_senders`、静音/接管/群冷却；只有全部通过且开启多模态才处理。图片消息豁免 `wake_prefixes`（图片本身没法打文字前缀）。
2. **只读定位与内存解密（快速路径零目录遍历）**：从只读历史快照拿到图片行后，先用 `hardlink.db` 的 `md5` 索引做一次**只读 SQL**（显式检查 `!svc.read_injects()`，绝不走任何注入 payload）拿到精确 `.dat` 路径，再复用 `wxlink-media` 的 `decrypt_dat` 在**内存里**解密成图片字节——**不写任何明文图片临时文件到磁盘**，不留隐私残留。
   `hardlink.db` 尚未收录的刚下载新图，退到**有界目录兜底**：只查消息发生当月及相邻月份共 3 个月目录的 `Img` 子目录（带 **40ms 时间预算**与单目录 2000 项上限），且**只接受文件名直接含该消息 `md5` 的候选**（优先非 `_t` 缩略图的原图；同一张图兜底后**冷却 30 秒**防反复重扫磁盘，快路径 SQL 不受冷却影响）。**绝不按 mtime 抓「时间最接近但 md5 不匹配」的其它文件冒充原图**——实测微信 PC 常只下载部分群图，mtime 兜底会把邻近旧图发给模型导致张冠李戴或两条消息附同一张图。解析消息 XML 前会先对 `MessageRow.body` 做 hex 解码（在线 SQL 以 `hex()` 存原始压缩字节），确保能拿到真实 `md5` 走通 `hardlink.db` 精确快路径。尾部 XOR key 无法确认或缺少 JPEG `FF D9` 结束标记的残缺文件直接拒绝附带，绝不把「上半真图+下半全灰」的残缺解码喂给模型；多张图片 URL 在本轮内去重。账号根目录取只读后端当前 `db_storage` 的父目录，和历史读取严格同账号。
3. **压缩与编码格式**：JPG / PNG / BMP 在内存中解码、按 `max_image_edge` 等比缩小并重编码为 JPEG；WebP / GIF 在 6MB 以内原样透传为 `image/webp` / `image/gif` data URL（主流视觉接口原生支持）。协议格式用 OpenAI 标准 `content` 数组（`text` + `image_url`），无图消息序列化与旧版逐字节一致，不影响前缀缓存。
4. **V2 图片密钥按需后台只读探测与缺图防幻觉**：部分微信版本 `.dat` 是 V2 AES 加密。第一次遇到缺密钥时本轮不阻塞等待（触发后台独立线程在 **20 秒硬预算内**只读扫描主微信进程内存找密钥，`ReadProcessMemory` 不注入、不调用任何函数；扫到后先交叉解一张样本图验证才写进进程内存缓存，失败冷却 60 秒防反复扫）。**本轮未附上像素的图片，提示词会如实写「本次未附上像素」并明确告知模型看不到画面、不要编造、可请对方稍后再发一次，绝不声称像素已附在末尾**——避免模型收到「看图」指令却收到 0 张图而回答「图片一片白」。密钥就绪后，后续所有图片请求立即直接解密。engine 内置 bot 与独立 `wxlink-bot` 共用同一读图入口与共享密钥缓存。
5. **编号绝不张冠李戴 + 预算不超标**：状态机先读像素拿到**实际成功的图片列表**，再按成功顺序把「第 1 张图 / 第 2 张图」编号写进本轮文字（全部在 `context_builder` 计算前，完整纳入 token 预算），第 1 张失败第 2 张成功时第 2 张会正确标为「第 1 张图」而不是「第 2 张图」。`context_length` 紧预算重试会原样继续携带这批图片。
6. **不支持视觉的模型自动降级**：若端点返回 400 且明确是「不支持图片 / vision / image_url」类错误（排除 `context_length` 超限错误以免和紧预算重试打架），`strip_images_on_reject` 会自动剥离 `image_url` 只带文字再试一次，并在**原本带图的消息末尾追加「图片已被移除、你当前看不到任何图片画面、请勿描述或编造」**的系统提示（不影响 system 与原本无图的纯文本消息），防止剥图后文本还写着「像素已附在末尾」误导模型编画面。
7. **模型选择与沙盒自测**：请使用支持 OpenAI 视觉输入的模型（具体以端点能力为准）。「从端点拉取可用模型」返回的 `supports_vision_hint`（界面「视觉」标签）**优先读端点 `/models` 返回的 `supports_images` 布尔值与 `input_modalities` 是否含 `image`**，两者都没给时才回退到模型名关键字推测（因此名为 `kimi-k3.2-flash` 等不带 `vl` 字样但端点声明支持图片的模型也能被正确标为支持视觉）。想不往群里发测试消息就验证看图链路：在聊天页「Bot调试 → 回复试算沙盒」勾选「附带本地最近图片像素」后点「调模型试回」（需先保存配置开启 `[multimodal]`，对应 `bot_test` 的 `include_images=true`），沙盒会读取该会话最近最多 `max_images_per_turn` 张本地图片真实解密编码后发给模型，并返回/展示实际附图张数 `images_attached`（为 `0` 时 `note` 写明原因，base64 不进 IPC 文本预览，全程绝不向微信发消息）。
