# 测试：自己把自己锁死

> 这是 [试错记录索引](../LESSONS.md) 里的一条。

### 当时的想法

配额测试需要串行（共享状态文件），所以拿被测模块的锁来互斥：

```rust
fn fresh() -> MutexGuard<'static, ()> {
    let g = LOCK.lock().unwrap();   // ← 被测代码的锁
    reset_state();
    g
}
```

### 实际结果

11 个测试里 7 个**跑 60 秒不返回**，测试进程挂死。

### 根因

`fresh()` 拿到了 `LOCK`，然后测试体里调 `check()` —— 而 `check()` 内部也要 lock `LOCK`。
`std::sync::Mutex` **不可重入**，同一线程第二次 lock 直接死锁。

### 修法

用一把**测试专用**的锁，和被测代码的分开：

```rust
static TEST_LOCK: Mutex<()> = Mutex::new(());
fn fresh() -> MutexGuard<'static, ()> {
    let g = TEST_LOCK.lock().unwrap();
    reset_state();   // 这里拿被测锁是安全的：本线程没持有它
    g
}
```

### 教训

**测试用的互斥锁不能复用被测代码的锁。**
看上去「反正就是要串行」，实际会死锁。

征兆很好认：测试不报错、不超时、就是一直跑。
---
