# 监控：只改状态不启线程

> 这是 [试错记录索引](../LESSONS.md) 里的一条。

### 当时的想法

`Engine::watch_set` 有了 `running`/`targets` 字段，改它、返回 `ok` 就够了。

### 实际结果

客户端收到 `running: true`，以为监控启动了。
**实际根本没有线程在跑 —— 一条消息都收不到。**

界面显示完全正常，日志没有任何错误。

### 根因

监视线程由 `main.rs` 管理（它要和事件广播、配置热重载协同），
而 `Engine` 只记录了状态。两者之间没有任何连接。

### 修法

Engine 发命令给 main：

```rust
pub enum WatchCmd { Restart(Vec<String>) }
engine.attach_watch_cmd(tx);
// watch_set 里：tx.send(WatchCmd::Restart(targets))
// main 循环里：restart_watch(&mut watch_session, &targets, ...)
```

### 教训

**「报告成功」和「真的做了」是两件事。**
凡是有副作用的 API，返回值必须来自副作用真的发生之后，
而不是来自「我把参数存下来了」。

这类 bug 最难查：没有错误、没有日志、界面正常。

---
