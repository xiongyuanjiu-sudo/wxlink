# 发送者 ID 解析（2026-11-11 全面修订）

> **本文在 2026-11-11 被整体重写。旧版本的两条「一句话结论」都已被证伪，
> 照着它写代码会直接认错人。** 历史推理过程保留在文末，因为它本身是一个
> 很典型的「静态推理看起来完全合理、结论完全错误」的案例。

---

## 一句话结论（实测版）

**`real_sender_id` 是它所在那个分库自己的 `Name2Id` 表的 rowid，不是一个全局编号。**

每个 `message_N.db` 里都有一张：

```sql
CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER)
```

`real_sender_id` 对应**同一个库里**这张表的 rowid。不同分库的编号体系完全独立。

---

## 实测数据（微信 4.2.0.52，本机 wxid_demoself）

| 分库 | Name2Id rowid | username | 含义 |
|---|---|---|---|
| message_3.db | 1 | wxid_demoself | 我 |
| message_3.db | 55 | wxid_demopeer | 小满 |
| message_2.db | 2 | wxid_demoself | 我 |
| message_2.db | 61 | wxid_demoother | 阿澈 |
| message_0.db | 4 | wxid_demoself | 我 |
| message_0.db | 675 | wxid_demoother | 阿澈 |

同一个「我」在不同分库里编号不同：

```text
message_0.db  -> 4
message_2.db  -> 2
message_3.db  -> 1
```

这条数据直接推翻了旧结论「real_sender_id == 1 表示本机发送」——
那个规则**只在 message_3.db 恰好成立**。

---

## 三张容易混淆的表

| 表 | 所在库 | 编号含义 | 能否解析消息发送者 |
|---|---|---|---|
| `Name2Id` | 每个 `message_N.db` 各自一张 | 该分库内部的发送者/会话索引 | **能，这是唯一正确的来源** |
| `SenderName2Id` | `message_resource.db` | 全局的**资源/媒体**发送者索引 | 否，是另一套编号 |
| `name2id` | `contact.db` | 联系人索引 | 否 |

旧版本文档把 `SenderName2Id` 当成 `real_sender_id` 的映射。
实测反例：`SenderName2Id` 里 `rowid=55` 是 `wxid_demoother`（阿澈），
而 message_3.db 里 `real_sender_id=55` 是 `wxid_demopeer`（小满）。

用错表的直接后果（真实 bug）：

```text
$ wxlink read 小满 8
  [1794312913] wxid_demoother: 你好呀     <- 把小满说成了阿澈
```

---

## 代码怎么用

`wxlink_core::sender` 模块封装了全部逻辑：

```rust
use wxlink_core::sender;

// 判断某条消息是不是本机发的
// 前提：先拿到「本机 wxid」
let is_me = sender::is_self_resolved(&username, Some(&own_wxid));

// 批量解析某个分库的 sender id -> username
let map = sender::resolve_senders_in_db(&svc, "message_3.db", &[55])?;
// { 55: "wxid_demopeer" }
```

### 本机 wxid 从哪来

**不要额外 Discover。** 从 `%TEMP%\wxlink-handles.json`（payload 本来就会写，TTL 60s）
里读一个 `db_storage` 路径，取上一级目录名，从**末尾**剥掉 `_xxxx` 后缀：

```text
C:\Users\x\Documents\xwechat_files\wxid_demoself_da91\db_storage\...
                                          ^^^^^^^^^^^^^^^^^^^^^^^^^
                                          剥掉 _da91 -> wxid_demoself
```

★ **必须从末尾剥**：`wxid_demoself` 自己也含下划线。

---

## 实现里的一个坑：LEFT JOIN 会让整条 SQL 失败

把 `LEFT JOIN Name2Id` 直接塞进消息查询是最省事的写法（也很快：
实测读 20 条，纯注入 403ms vs 带 JOIN 153ms，JOIN 没有任何额外开销）。

但有个隐患：**只要某个分库没有 `Name2Id` 这张表，整条 SQL 就 prepare 失败，
该库的消息会全部消失。**

这比认错人严重得多 —— 认错人至少还能看出不对，消息消失是**静默失效**。

所以配了一个探针：

```sql
SELECT count(*) FROM sqlite_master WHERE lower(name)='name2id'
```

它和数据查询共用**同一次** `sql_batch`，正常路径零开销。
探针说没有这张表时，退化成不带 JOIN 的查询。

同理，全局 `SenderName2Id` 的兜底被**收窄**到「探针说该库没有 Name2Id」时才走。
写成「解析不出来就兜」等于拿另一套编号猜人 —— 正是本文要修的 bug 本身。

---

## 教训

### 1. 「查得到」不等于「查对了」

旧结论是从「`real_sender_id` 是整数 + 找到一张整数到名字的表」推出来的。
每一步都看起来合理，但结论完全错。**中间缺的是运行时验证**：随便发几条消息，
看真实的 id 分布，立刻就能证伪。

### 2. 巧合成立的常量最危险

「`real_sender_id == 1` 表示本机发送」在 message_3.db 上 100% 成立
（恰好那个库里「我」就是 1）。这种**在样本上永远成立**的规则，
会让人以为它验证过了，直到换一个分库才炸。

问自己：**这个结论是在几个不同的输入上成立的？**

### 3. 表名大小写陷阱

SQLite 表名不区分大小写。`contact.db` 里有个小写 `name2id`，
`message_N.db` 里是 `Name2Id`，`message_resource.db` 里是 `SenderName2Id`。
写查询前先 `SELECT name FROM sqlite_master` 确认真有哪些表。

### 4. 宁可显示 `id=24` 也不要猜

解析失败时显示原始 id 是**诚实的**：用户能看出「这里没解析出来」。
猜一个名字是**欺骗性的**：看不出错，直到发现对话内容对不上人。

---

## 附：旧版结论错在哪（保留作反面教材）

旧版本文档的两条「一句话结论」：

> 1. `real_sender_id` 不属于 `contact.db` 的 `name2id`，
>    它的映射表在 `message_resource.db` 的 `SenderName2Id`。
> 2. `real_sender_id == 1` 表示本机发送。

**第一条**：前半句「不属于 contact.db 的 name2id」是对的。
但「在 SenderName2Id」错了，实际在每个分库自己的 `Name2Id`。

**第二条**：只在 message_3.db 成立。message_0.db 里「我」是 4，message_2.db 里是 2。

旧文档给出的推理链是：

```text
1. 看到消息表有 real_sender_id 字段，值是整数
2. 在 contact.db 里找到 Name2Id 表，也是整数 -> username
3. 于是认为 real_sender_id 对应 Name2Id.rowid
4. 查 rowid=1 -> notifymessage
5. 得出错误结论：「发送者都是通知消息」
```

第 2~4 步的**方向**是对的（确实要找一张整数到名字的表），
错在**没意识到每个分库有自己的一张表**，拿了一张全局的表去对。

当时用来证伪的验证是「给 filehelper 发 75 条，全部 real_sender_id=1」。
这个验证恰好只覆盖了 message_3.db（新消息都写在那里），所以「1 = 我」被确认了 ——
**但结论被过度泛化到了所有分库**。

这就是第 2 条教训说的：验证样本的覆盖范围决定了结论的适用范围。
