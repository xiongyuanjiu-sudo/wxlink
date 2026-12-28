# 命名管道：`try_clone` 不能用于一读一写

> 这是 [试错记录索引](../LESSONS.md) 里的一条。

### 当时的想法

GUI 要同时做两件事：

1. 一个线程**阻塞**在 `recv` 上收 engine 的推送事件
2. 另一个线程发请求

单个 `Connection` 的 `recv`/`send` 都要 `&mut self`，做不到同时。
所以做了 `try_clone()`（底层 `File::try_clone` -> `DuplicateHandle`），
并在文档里写「一读一写是正确用法」。

### 实际结果

**第二个请求永久挂住。**

现象（GUI 的 live 联调测试）：

```text
[worker] 发 id=1 op=sessions
[reader] 2360 字节: {"id":1,"ok":true,...}   <- 成功
[worker] 发 id=2 op=read
（静默 30 秒，engine 侧日志显示根本没收到这个请求）
```

### 怎么定位的

逐层排除：

| 怀疑对象 | 怎么验 | 结果 |
|---|---|---|
| engine 挂了？ | `Get-Process wxlink-engine` | 活着 |
| engine 太慢？ | `wxlink-ctl read --target ...` | 1051ms 正常返回 |
| 协议不对？ | 用 `wxlink-ctl` 发同样的 JSON | 正常 |
| 请求写失败了？ | 看 `write.send()` 返回值 | 返回 Ok |
| **连接有问题？** | **单句柄连发 5 个请求** | **全部成功** |
| **clone 有问题？** | **`try_clone` 一读一写，4 个请求** | **第 2 个挂住** |

对照数据：

```text
单句柄串行：ping 63ms / sessions 1371ms / read 557ms / read 446ms / status 69ms  <- 全过
```

### 结论

`DuplicateHandle` 复制出的**同一个内核管道对象**的第二个句柄，
在「一个句柄阻塞读 + 另一个句柄写」这个组合下会丢帧。

具体哪个环节丢的**没有继续深挖** -- 这条路没有正确用法，挖下去没收益。

### 正确做法

**一个连接、一个句柄、一把锁：**

```rust
let conn: Arc<Mutex<Connection>> = ...;

// 读线程：先探测（不阻塞），有数据才拿锁真读
loop {
    {
        let c = conn.lock().unwrap();
        match c.has_data() {
            Ok(true) => {}                                   // 有数据
            Ok(false) => { drop(c); sleep(10ms); continue; }  // 放锁再睡
            Err(_) => break,                                  // 断线
        }
    }
    let text = { let mut c = conn.lock().unwrap(); c.recv()? };  // 尽早放锁
    dispatch(text);   // 处理时**不要**持锁，否则写线程饿死
}

// 写线程
{ let mut c = conn.lock().unwrap(); c.send(&text)?; }
```

代价是读写不能真正并发。对这个协议完全够用 --
请求/响应是低频的（人点一下一次），事件推送也低频（有人发消息才推）。

`has_data()` 用 `PeekNamedPipe`，只报字节数不移动读指针。
验证测试：`has_data_then_recv_supports_many_sequential_requests`（连发 5 轮全对）。

### 教训

「复制句柄就能并发读写」听起来天经地义，实际不是。
**Windows 命名管道的并发语义要实测，不能靠类比文件句柄推断。**

---
