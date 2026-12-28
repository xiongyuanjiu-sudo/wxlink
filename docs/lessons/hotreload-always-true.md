# 热重载：把「永远为真」写成了条件

> 这是 [试错记录索引](../LESSONS.md) 里的一条。

### 当时的想法

```rust
let changed = match &watch_session {
    None => true,
    Some(_) => true,   // ← 永远为真
};
if changed { restart_watch(...) }
```

看起来是「没有就启动，有就重建」，很合理。

### 实际结果

**每次保存配置文件都会重启监视线程**，哪怕只改了一个关键词。

症状：

- 日志刷屏「[监控] 已启动，监视 1 个会话」
- 每次改配置都有一段**监视空窗期**（旧线程已停、新线程还没起来），可能漏消息
- 重启要等最多 3 秒，期间 engine 主循环卡住

### 修法

比较实际内容：

```rust
let changed = match &watch_session {
    None => !targets.is_empty(),
    Some(_) => engine.watch_status()["targets"] != json!(targets),
};
```

### 教训

`Some(_) => true` 这种「所有情况都返回同一个值」的 match，
通常是**没想清楚分支**的信号。看到它就停下来想：这两个分支真的该一样吗？

---
