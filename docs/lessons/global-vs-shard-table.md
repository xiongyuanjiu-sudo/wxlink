# 全局表 vs 分库表：一个"恰好成立"的常量把人认错了

> 这是 [试错记录索引](../LESSONS.md) 里的一条。

### 当时的想法

消息表里有个 `real_sender_id` 整数，`message_resource.db` 里有个
`SenderName2Id(rowid, user_name)` 表看着就是给人用的映射，
于是直接 `SELECT user_name FROM SenderName2Id WHERE rowid = real_sender_id`。

同时观察到「自己发的消息 `real_sender_id` 恒为 1」——
给 filehelper 发了 75 条实测全部是 1，还写进了文档和单元测试。

### 实际结果

两个结论**都是错的**，而且错得悄无声息：

| 症状 | 根因 |
|---|---|
| `wxlink read 小满 8` 输出 `wxid_demoother: 你好呀` —— 把小满说成了阿澈 | 用全局表解析分库编号 |
| 跨库读历史时自己的消息被判成别人发的 | `real_sender_id == 1` 只在当前热库成立 |

实测数据（微信 4.2.0.52，账号 wxid_demoself）：

| 分库 | Name2Id rowid | user_name | 含义 |
|---|---|---|---|
| message_3.db | 1 | wxid_demoself | **我** |
| message_3.db | 55 | wxid_demopeer | 小满 |
| message_2.db | 1 | 90000000002@chatroom | **群，不是人** |
| message_2.db | 2 | wxid_demoself | 我 |
| message_2.db | 61 | wxid_demoother | 阿澈 |
| message_0.db | 4 | wxid_demoself | 我 |
| message_0.db | 675 | wxid_demoother | 阿澈 |

对照全局表 `message_resource.db / SenderName2Id`：rowid=1 是**空串**，
rowid=55 是 wxid_demoother（阿澈）。两套编号毫无关系。

### 为什么"实测 75 条都是 1"没能证伪它

因为那 75 条**全部落在同一个分库**（当前热库 message_3.db），
而恰好那个库里"我"就是 1。样本再多，只要作用域没变，就永远验证不到。

分库架构下，任何"编号 → 实体"的映射都有一层**作用域**必须先问清楚：

`text
这个 rowid 是全局的，还是这个库自己的？
`

消息库是按年切分的（见 SHARDING.md），每切一次库就换一套编号。
所以 `real_sender_id` 的正确读法是：

`sql
SELECT m.local_id, n.user_name
FROM "Msg_xxx" AS m
LEFT JOIN Name2Id AS n ON n.rowid = m.real_sender_id
`

而 `is_self` 的正确判据是「解析出的 username == 本机 wxid」，
本机 wxid 从库文件路径反推（`...\xwechat_files\wxid_demo_da91\db_storage\...`，
去掉末尾 `_da91` 随机后缀；注意 wxid 自己就含下划线，必须剥**末尾**那段）。

### 修法的细节：为什么加探针

`LEFT JOIN Name2Id` 有个坑：一旦某个分库**没有**这张表，
**整条 SQL 都会 prepare 失败**，那个库的消息会全部消失 ——
比"名字显示错"严重得多（监控会静默失效，最难查）。

所以数据查询后面跟一条探针（`SELECT count(*) FROM sqlite_master
WHERE lower(name)='name2id'`）**塞进同一次** `sql_batch`：
探针说没有的库，就退回"不 JOIN"，只是显示 `id=55`，消息还在。
探针和数据共享一次注入，正常路径零额外开销。

### 教训

1. **"实测过"不等于"结论成立"，要看样本落在哪个作用域里。**
   同一个热库里测一万次，也证明不了跨库行为。
2. **字段名带 `id` 的，先确认它是哪个表的 rowid。**
   本项目里叫 name2id / SenderName2Id / Name2Id / ChatName2Id 的表
   有四张，编号体系两两独立。
3. **常量型规则（`== 1`）尤其危险**：它没有名称、没有注释能提醒
   读者"这只在一个库成立"，读代码的人只会看到它"一直是对的"。

---
