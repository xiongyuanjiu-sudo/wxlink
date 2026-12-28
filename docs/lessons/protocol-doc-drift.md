# 协议：文档和实现分叉

> 这是 [试错记录索引](../LESSONS.md) 里的一条。

### 当时的想法

先写 `docs/GUI-PROTOCOL.md` 定契约，再让 engine 和 GUI 各自实现。

### 实际结果

三处对不上：

| 字段 | 文档 | 实现 |
|---|---|---|
| `rate_limit.min_interval_secs` | u64 | f64（序列化成 `2.0`） |
| `rate_limit.per_secs` | u64 | f64 |
| 限流运行时计数 | 平铺在 `rate_limit` 下 | 多包了一层 `state` |
| `bot` 停止时 | 全字段 | 只有 `running: false` |
| `read` 的 `type` | 示例写的是 `1`，未标宽度 | u32 装不下，真机有 317827579953 |

症状：GUI 严格按文档解析，报

```text
invalid type: floating point 2.0, expected u64
```

**单元测试各自都通过，只有真机联调才暴露。**

### 修法

1. engine 侧统一转整数、平铺字段、补全字段
2. 加**真进程契约测试**（`crates/wxlink-engine/tests/engine_live.rs`），
   启动真 engine 走真管道，断言形状：
   - `rate_limit_fields_are_integers_not_floats`
   - `rate_limit_runtime_counters_are_flat_not_nested`
   - `bot_status_shape_is_stable_whether_running_or_not`
3. 文档补上字段类型约定表

### 教训

**契约文档必须配契约测试。**
只写文档不测试，等于没写 -- 实现会漂移，而且漂移时没有任何提醒。

### 补充：`type` 字段的宽度也是契约的一部分

`read` 返回的 `type` 是微信的 `local_type`，**复合值**（高 32 位存子类型）。

实测：`1`（文本）、`3`（图片）、`47`（表情）、`25769803825`、
`244813135921`（引用消息）、**`317827579953`**（最大）。

317827579953 需要 39 位，`u32` 上限是 4294967295。

GUI 的 DTO 声明成 `u32`，解析真实数据时报：

```text
read 形状不对: invalid value: integer 244813135921, expected u32
```

**一个畸形 type 会让整个会话的 read 响应解析失败** ——
表现是整个消息区空白，日志里只有一句「形状不对」。

现在是 `read_message_type_is_64bit_not_u32` 这条契约测试守着。

教训：**写契约文档时，数字字段必须标宽度**。
只写一个示例值 `1`，读者会默认它是小整数。

---
