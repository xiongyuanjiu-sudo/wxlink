# 清理：用进程内计数器节流，对短命进程永远不触发

> 这是 [试错记录索引](../LESSONS.md) 里的一条。

### 当时的想法

`cleanup_old()` 每次注入都调，扫 %TEMP% 有成本，所以节流：

```rust
static CLEANUP_TICK: AtomicU64 = AtomicU64::new(0);
const CLEANUP_EVERY: u64 = 20;

let n = CLEANUP_TICK.fetch_add(1, Ordering::Relaxed);
if n % CLEANUP_EVERY != 0 { return; }   // ← 问题在这
```

对**长期运行的进程**（engine、bot）完全没问题：调 20 次后总会轮到一次。

### 实际结果

对**短命进程**（`wxlink-ctl`、CLI 每次一条命令）是灾难：

进程启动时计数器从 0 开始，只调 1~2 次 `cleanup_old`，
`n % 20` 永远是 0 或 1 —— **清理几乎永远不执行**。

实测：`%TEMP%` 积了 **30.38 MB / 76 个响应文件**，
而 TTL 是 10 分钟、大小上限是 32 MB —— 按设计早该被删了。

### 修法

节流用**落盘的时间戳**，跨进程有效：

```rust
const CLEANUP_EVERY_SECS: u64 = 60;

let last = last_cleanup_secs();   // 读 %TEMP%\wxlink-cleanup-stamp
let now = now_secs();
if now.saturating_sub(last) < CLEANUP_EVERY_SECS { return; }
mark_cleanup_now();
```

### 教训

**进程内的节流计数器只对长命进程有效。**
凡是可能被短命进程调用的清理/维护逻辑，节流依据必须是**跨进程可见**的东西
（文件时间戳、锁文件、注册表项）。

这个 bug 特别隐蔽：清理代码本身完全正确，只是从没被调用过。

---
