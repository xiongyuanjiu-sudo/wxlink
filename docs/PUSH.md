# MCP 服务端推送（自动回复的基础设施）

> 目标：让 MCP 客户端**不用轮询**就能在微信来消息时立刻知道。
> 这是做自动回复托管助手的必需能力，也是选方案 A 的原因。

---

## 为什么必须改架构

### 旧模型：一问一答，没有推送

```rust
for line in stdin.lock().lines() {
    let resp = handle_line(line);   // 同步执行工具
}
```

两个致命问题：

1. **工具有多慢，整个进程就卡多久。** `wx_watch` 一调用，
   主循环停在 `handle_line` 里，这期间**读不到新请求**，
   也没法主动发任何东西。
2. **没有任何服务端主动通道。** 协议上服务端只能应答，不能通知。

实测 `wx_watch(8s)` 阻塞 **9.32 秒**才返回。
想靠它做自动回复，只能"设 2 秒窗口 -> 等 2 秒 -> 再设一次"，
端到端延迟 5~10 秒，而且每个来回都烧 token。

### 新模型：engine 订阅者模式（MCP 不自己跑监视线程）

```text
微信只读快照 -> engine 监视线程（按 WatchHub 并集盯表） -> engine 事件广播
                                                          │
                                        ┌─────────────────┴─────────────────┐
                                        ▼                                   ▼
                                GUI / 其它管道客户端              wxlink-mcp 订阅线程
                                          （engine 广播事件，本地按 targets 过滤后转发）
                                                                           │
                                                                           ▼
                                                                 notifications/message
```

| 线程 | 职责 |
|---|---|
| MCP 主线程 | 只读 stdin，把请求塞进队列，立刻回来读下一行 |
| MCP worker | 串行执行工具调用，把响应写 stdout |
| MCP 订阅线程（`mcp-event-sub`） | 挂一条独立命名管道连接，把 engine 的 `message` 事件按自己的 `targets` 过滤后转成 `notifications/message`；engine 断开后重连并**只恢复自己的订阅** |

> 早期文档写过「MCP 内部起一个 watch 线程轮询微信库」，那是旧版实现。现在监控统一由 engine 执行，
> MCP 只是 engine 的一个具名订阅者（`subscriber = "mcp:<实例id>"`），避免两边重复轮询，
> 也避免 MCP 调用 `watch_set` 覆盖或停掉 bot 的输入源。
>
> `wx_watch_start` 是非阻塞的：它立即返回 `ok:true`，后台订阅线程再连接 engine 并发送长连接 `WatchSet`。
> 只有 engine 明确返回订阅成功才视为订阅生效；500ms 读超时切片只回循环头检查停止标志与订阅确认超时（保留半帧继续拼，不误重连）。
> 连接失败、序列化/发送失败、订阅确认超时（10s）、engine 拒绝或断线才走 `500ms` 起步、上限 `10s` 的指数退避重连。
> engine 未启动时 `start` 不会硬失败，后台线程会持续重试。

**stdout 是行协议，两个线程同时写会把 JSON 撕裂成半行**，
客户端直接解析失败。所以所有写操作都要过同一把锁。

---

## 协议选择：notifications/message

MCP 里服务端主动发起的能力只有三种：

| 能力 | 用途 | 适不适合 |
|---|---|---|
| `notifications/message` | 通用日志通道，`data` 是任意 JSON | ✅ **选它** |
| `sampling/createMessage` | 服务端反向请求模型生成 | ❌ 是请求要等响应，客户端多未实现 |
| `notifications/resources/updated` | 资源变更 | ❌ 要先实现 resources 体系，过重 |

规范原文（2024-11-05）：

```typescript
export interface LoggingMessageNotification extends Notification {
  method: "notifications/message";
  params: {
    level: LoggingLevel;      // debug|info|notice|warning|error|critical|alert|emergency
    logger?: string;
    data: unknown;            // 任意 JSON 可序列化
  };
}
```

`data: unknown` 是关键 —— 可以直接塞结构化消息对象，不用编码成字符串。

### 必须声明 capability

```json
{"jsonrpc":"2.0","id":1,"result":{
  "protocolVersion":"2024-11-05",
  "capabilities": {
    "tools": {},
    "logging": {}        ← 没有这个，客户端可以合法忽略推送
  },
  "serverInfo":{"name":"wxlink","version":"0.1.0"}
}}
```

---

## 实际推送的 JSON

```json
{"jsonrpc":"2.0","method":"notifications/message","params":{
  "level":"info",
  "logger":"wxlink",
  "data":{
    "event":"message",
    "db":"message_3.db",
    "table":"Msg_9e20f478899dc29eb19741386f9343c8",
    "local_id":"847",
    "id":"message_3.db|Msg_9e20f478899dc29eb19741386f9343c8|847",
    "msg_key":"message_3.db|Msg_9e20f478899dc29eb19741386f9343c8|847",
    "time":1794292336,
    "type":1,
    "kind":"text",
    "text":"你好",
    "is_self":false,
    "sender_id":"2",
    "sender_wxid":"wxid_member",
    "group_sender":null,
    "sender_name":null,
    "is_group":false,
    "at_users":[],
    "quote_text":null
  }
}}
```

`id` 与 `msg_key` 均为 `"{db}|{table}|{local_id}"`（包含分片库名，跨分库绝不撞号）；
`is_group` 按会话是否群聊判断（不再用 `group_sender` 是否非空来猜）。

字段说明：

| 字段 | 说明 |
|---|---|
| `db` | 哪个分片库。**去重必需**，见下文 |
| `local_id` | 该库内的消息序号 |
| `id` | `db\|table\|local_id` 三元组组合（与 `msg_key` 相同） |
| `kind` | 解析后的类型（text/emoji/image/quote/file/...）|
| `text` | 已解析的可读文本 |
| `is_group` / `group_sender` / `sender_name` | 群消息才有 |

---

## 去重：为什么必须用三元组

微信的消息表是**分片**的：

```text
Msg_9e20f478...c8  ← 同一个会话
  ├── message_0.db   里也有这张表
  ├── message_1.db   里也有
  ├── message_2.db   里也有
  └── message_3.db   里也有（新消息写这里）
```

而 **`local_id` 是每个库各自从 1 开始的**。

所以：

| 用的键 | 后果 |
|---|---|
| 只用 `local_id` | 不同库的不同消息被判成同一条 -> **漏推** |
| 只用 `table + local_id` | 同上，table 在每个库都一样 |
| `db + table + local_id` | ✅ 全局唯一 |

这不是理论问题 —— 旧 `WatchedMessage` 结构里**根本没有 `db` 字段**，
所以这个 bug 是这次改架构时才暴露出来的。现在补上了。

### 去重表落盘与多客户端隔离

去重表位于 WxLink 运行数据目录 `data/wxlink-push-seen.json`（不再放 `%TEMP%` 避免系统清理后重推历史；
旧 `%TEMP%\wxlink-push-seen.json` 仅在新文件不存在时一次性读入兼容），保留最近 5000 条，
按 MCP 订阅实例分开命名空间（不同 MCP 客户端各自维护去重视图，**绝不因另一个客户端推过就把自己的消息吞掉**），
落盘时机：运行中每推满 20 条新消息落盘一次去重快照；`wx_watch_stop` 和进程正常退出（`shutdown`）
只在内存去重表自上次成功落盘后有新增 key（`seen_dirty`）时才补写一次，干净退出零磁盘 I/O、文件 mtime 不变。
正常停止会把剩余未落盘的去重键落盘；若进程被强杀或意外崩溃，自上次快照之后尚未落盘的那一小批 key 来不及写盘，
重启从各命名空间并集重新播种后，这一小批消息**可能重推一次**（正常停止不会因此重推）。
重启播种按各命名空间各自末尾向前 round-robin 公平取样（去重后凑满 5000 个 key），避免单实例写满 5000 键时挤掉其它实例的近期键。

**为什么必须落盘**：进程重启后如果把历史消息重推一遍，
自动回复就会把很久以前的消息再回一次 —— 对方会觉得很诡异。

**与 bot 隔离**：`wx_watch_start` 只注册/更新 MCP 自己的具名订阅，`wx_watch_stop` 只撤掉这个订阅。
即使 MCP 断开重连，也不会改动 engine 里 bot 订阅的 `targets`。

---

## 自身消息过滤（skip_self）

```rust
let skip_self = { p.skip_self };
if m.is_self && skip_self { skipped_self += 1; return; }
```

**默认开启，这是自动回复的安全阀。** 如果不滤掉自己发的消息：

```text
对方发"在吗" -> 我们回复"在" -> 监听到"在"（自己发的）-> 以为收到新消息
-> 回复"在" -> ... 无限循环
```

实测监控 `filehelper` 并发送消息，`skipped_self` 从 0 涨到 1，确认生效。

### 为什么还要留一个 false 开关

**文件传输助手是特例**：它的所有消息 `real_sender_id` 都等于 **1**，
而在消息所在的那个分库里，`Name2Id` 表 rowid=1 对应的正是本机 wxid。

也就是说手机发给文件传输助手的内容，在数据库里和自己发的一模一样，
过滤掉就什么都收不到。实测 88 条历史消息全部是 `real_sender_id=1`。

> 注意：**`real_sender_id == 1` 只在部分分库表示本机发送**。
> 这是 2026-11-11 修正的：真正的判定依据是
> 「解析出的 username == 本机 wxid」，不是硬编码的 1。
> filehelper 之所以全是 1，是因为它的消息恰好都写在「我 = 1」的那个分库。
> 详见 [SENDER.md](../SENDER.md)。

所以留了 `skip_self: false`，**仅供验证推送通路**。
自动回复场景必须保持 true。

---

## 新增工具

| 工具 | 作用 |
|---|---|
| `wx_watch_start` | 启动后台推送。`targets` 必填（至少一个会话）|
| `wx_watch_stop` | 停止推送 |
| `wx_watch_status` | 查运行状态、已推条数、过滤条数、去重表大小 |

`targets` 强制必填的原因：全量监控要盯 **572 张表**，
每轮成本极高，只适合手动看一眼，不能常驻。

---

## 历史旧架构实测数据（MCP 本地监视线程时代，当前 engine 订阅链路不再执行这些步骤）

> 下表及「延迟链路」记录的是早期 MCP 本地监视线程扫库时代的实测结果；当前 MCP 不本地扫库，
> 不再执行 prime 游标、`stat -wal` 或 200ms 本地轮询，实时消息由 engine 订阅链路广播给 MCP 后本地过滤转发。

| 项目 | 结果 |
|---|---|
| `wx_watch_start` 耗时 | **1.13 s**（含定位表 + prime 游标）|
| 推送运行时 `send` 耗时 | **0.40 s**（与不推送时一致）|
| 空闲轮询开销 | `stat` 几个 -wal 文件，约 4 ms，**零注入** |
| 有新消息后扫描间隔 | 200 ms |
| 空闲退避上限 | 1.5 s |

延迟链路：消息落库 -> WAL mtime 变化 -> 下一轮 poll（≤1.5s 空闲 / ≤200ms 活跃）
-> 增量查询 -> 推送。**稳态 1 秒内可达**。

---

## 注入串行锁（并发安全的前提）

加了后台线程之后，**两个线程会同时注入 payload**，而 payload 侧的
`BUSY` 标志冲突时会直接退出、**不写响应** —— 宿主只能干等 90 秒超时。

所以宿主侧加了一把全局锁：

```rust
static INJECT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn call_payload(...) -> Result<Value> {
    let _guard = lock_inject();   // 排队，不并发
    ...
}
```

用 `Mutex` 而不是信号量：注入本来就是低速操作（0.35~1.3 秒），
并行只会互相干扰，排队反而更快也更好排查。

实测推送运行时 `send` 仍是 0.40 秒，说明排队没有可感知的代价。

---

## 客户端侧该怎么用

```text
1. initialize                        （客户端已自动做）
2. tools/call wx_watch_start
   {"targets":["wxid_xxx"]}          （一次就够，不用反复调）
3. 等 notifications/message 到达     （不要轮询！）
4. 收到后处理，需要回复时调 wx_send
5. 退出前调 wx_watch_stop            （只撤掉本 MCP 自己的订阅；进程退出断连后 engine 也会自动清理）
```

**注意**：不是所有 MCP 客户端都会把 `notifications/message` 呈现给模型。
如果客户端只是把它当调试日志打印，那这套推送对模型不可见。
旧的阻塞式 `wx_watch` 工具已移除（会卡死 MCP 请求处理），这种情况请使用轮询类工具（如 `wx_read`）
或把自动回复交给内置 bot / 外部守护进程。

---

## 自测接口

真实入站消息需要别人发微信才能触发，自动化测试造不出来。
所以提供 `wx_selftest_push`，走真实的 `forward_message` 转发通路（内部调 `forward_message_inner`
并跳过订阅表过滤，复用同一套去重、`skip_self`、序列化与写出），只把消息内容换成指定值。

安全约束：必须设置环境变量 `WXLINK_ALLOW_SELFTEST=1` 才可用，
避免被模型当成"伪造消息"的入口误调。

---

## 已知限制

| 限制 | 说明 |
|---|---|
| 依赖客户端支持 | 客户端不呈现 `notifications/message` 就没用 |
| 只监控指定会话 | 全量监控 572 张表成本太高，不支持常驻 |
| 群消息 @ 判断 | 推送带 `at_users`、`group_sender`、`sender_wxid`，外部 agent 结合会话上下文判断；需要触发内置 bot 请用 bot 配置 |
| 会话列表 | `wx_sessions` 走 engine 只读快照（不查 `SessionTable`）|
| 发送限流 | 外部 agent 调 `wx_send` 走 engine 统一白名单、版本护栏与发送限流；推送本身不做内容决策 |
