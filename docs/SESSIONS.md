# 会话发现（怎么知道"谁在找我"）

> 自动回复的第一个问题不是"怎么回复"，而是**"该回复谁"**。
> 本文记录怎么在 `SessionTable` 被禁用的情况下做到这件事。
> 2026-12-24 更新：本页的查询流程现在由只读快照后端提供，不再注入 payload；下文的
> 2.3 秒 / 5 次注入是解耦前的历史实测，当前边界与验证见[实时只读链路](READONLY.md)。

---

## 死路：SessionTable

直觉上会话列表就在 `session.db` 的 `SessionTable` 里。

**但 2026-11-10 00:25 查询它让微信进程卡死后崩溃。**

原因是该表背后是虚拟表或带触发器，查询会进入微信自己的业务逻辑。
这次事故之后 `sqlguard` 把它永久拉黑：

```rust
const BLOCKED_TABLES: &[&str] = &[
    "SessionTable",
    "SessionUnreadListTable",
    "SessionUnreadStatTable",
    "SessionDraft",
    "SessionDeleteTable",
];
```

`session.db` 里有 8 张表，其中 5 张被禁，剩下 `Name2Id`（只有 username 一列）
和几张空的 RedTips/NoContactInfo 表 —— 都拿不到会话列表。

---

## 解法：两步绕过去

### 第一步：表名反查会话

消息表命名规则是：

```text
Msg_<md5(username)>
```

验证：

```python
md5('filehelper') = 9e20f478899dc29eb19741386f9343c8
-> Msg_9e20f478899dc29eb19741386f9343c8   OK
```

md5 是单向的，**没法从表名反推 username**。
但反过来想：候选集合是有限的 —— `contact.db` 里只有 **8035** 个联系人。

所以：

```rust
for c in contact {                       // 8035 次
    let table = format!("Msg_{:x}", md5(c.username));
    by_md5.insert(md5后缀, c.username);   // 建反查表
}
```

**8035 次 md5 在内存里只需几毫秒**，比任何磁盘缓存都省事，
所以不落盘 —— 每次重建。

### 第二步：扫活跃度

对每张 `Msg_` 表查三个聚合值：

```sql
SELECT MAX(create_time), MAX(local_id), COUNT(*) FROM "Msg_xxx"
```

合并成 UNION ALL，25 张表一条 SQL：

```sql
SELECT 0, MAX(create_time), MAX(local_id), COUNT(*) FROM "Msg_a"
UNION ALL SELECT 1, MAX(create_time), MAX(local_id), COUNT(*) FROM "Msg_b"
...
```

577 张表 -> 24 条 SQL -> **一次注入**。

按 `MAX(create_time)` 倒序就是"最近在聊的会话"。

---

## 实测结果

```text
$ wxlink sessions 12

正在扫描消息表（约 10-15 秒）...
最近活跃的 12 个会话（扫了 577 张表，261 张能反查到会话）:

  文件传输助手                          819 条  4分钟前      跨4个分片
       filehelper
  示例大学交流群（校内通知）  [群]  145445 条  3小时前   跨4个分片
       90000000006@chatroom
  示例班级群                     [群]    5586 条  4小时前     跨4个分片
       90000000007@chatroom
  小怡                                 29254 条  15小时前    跨4个分片
       wxid_democontact2
  ...
耗时 4.5 秒   （此功能不查询 SessionTable，安全）
```

**4.5 秒扫完全部 577 张表**，其中 261 张能反查到会话 —— 
其余 316 张是已删除好友/已解散群的残留表（正常现象）。

---

## 为什么不去查未读

直觉上还想知道"哪些是**未读**"。有三个地方可能有：

| 表 | 状态 |
|---|---|
| `SessionUnreadListTable_1` | 已禁用（同一族，风险相同）|
| `SessionUnreadStatTable_1` | 已禁用 |
| `contact` 表里的 unread 字段 | 不存在 |

所以**目前拿不到"未读"状态**。

替代办法（客户端侧自己做）：

```text
1. 调 wx_sessions 拿到按时间倒序的会话列表
2. 记住你上次处理到哪个 (table, last_time)
3. 对比新的 last_time 是否变大 -> 有变化就是有新消息
```

配合 `wx_watch_start` 效果更好：推送直接告诉你哪条是新的，
根本不需要判断未读。

---

## 已知局限

### 1. 微信没打开的库查不到

微信**按需开关库**。当前可能只打开了 `message_0..3.db` 中的一部分。
没打开的库里的会话发现不了。

返回结果里有 `closed_dbs` 字段明确标出当前哪些库没开：

```json
{"closed_dbs": [], "tables_scanned": 577, "resolved": 261}
```

这次实测 4 个库全开着，所以是 `[]`。如果显示有库没开，
说明那次结果**不完整**。

### 2. 残留表反查不到

316 张表反查不到 username，因为对应联系人已从 `contact` 表删除。
这些表的数据仍在磁盘上，但对自动回复没意义，直接跳过。

### 3. 每次都要全量扫

没有增量机制 —— 每次调用都扫 577 张表。4.5 秒可以接受，
但**不适合高频轮询**。自动回复应该用 `wx_watch_start` 推送，
`wx_sessions` 只在启动时或手动查询时用。

### 4. COUNT(*) 是 O(n)

`COUNT(*)` 要全表扫描。577 张表里最大的 14 万行，
总耗时 4.5 秒里有一半是 COUNT。如果只要会话列表不要总条数，
理论上能再快一倍 —— 但 4.5 秒已经够用，没做这个优化。

---

## MCP 工具

`wx_sessions` 已从"不可用"改为"可用"：

```json
{"name": "wx_sessions", "arguments": {"limit": 20}}
```

返回：

```json
{
  "ok": true,
  "count": 6,
  "sessions": [{
    "username": "filehelper",
    "display": "文件传输助手",
    "is_group": false,
    "table": "Msg_9e20f478899dc29eb19741386f9343c8",
    "last_time": 1794292855,
    "idle_seconds": 362,
    "total": 819,
    "dbs": ["message_0.db", "message_1.db", "message_2.db", "message_3.db"]
  }],
  "tables_scanned": 577,
  "resolved": 261,
  "failed_dbs": [],
  "closed_dbs": []
}
```

`idle_seconds` 为 `-1` 表示从来没说过话。

---

## 自动回复的完整用法

```text
启动时：
  wx_sessions                  -> 看当前有哪些活跃会话
  wx_watch_start {targets:[…]} -> 盯住关心的几个

运行时：
  等 notifications/message     -> 不要轮询
  收到后 wx_read 看上下文      -> 需要才查
  wx_send 回复

用户主动问"谁找我了"：
  wx_sessions                  -> 按时间倒序
```
