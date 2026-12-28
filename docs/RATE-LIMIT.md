# 发送限流

> 目标：让自动回复不要像机器人。**未配置时完全无限制**，保持原有行为。

---

## 为什么需要

实测连发 3 条消息：

```text
#1  0.35s
#2  0.35s
#3  0.41s
```

**完全没有节流。** 而人手动发消息要打字、要思考、要切会话，
不可能 0.35 秒发一条。秒回 + 极稳定的间隔是很强的机器人特征。

---

## 设计原则：未配置 = 无上限

限流属于**部署策略**，不该由库替使用者做决定。

- 没写 `rate-limit.toml` → 完全不限流（和以前一模一样）
- 写了 → 按配置执行

这样既不影响现有用法，需要的人又能显式开启。

**热生效**：`Service::send` 每次真发前通过 `RateLimit::load_cached_or_default`（按 `(len, mtime)` 缓存，未变不重复解析 TOML）读取 `rate-limit.toml`（含 `WXLINK_RATE_LIMIT` 覆盖路径），所以 engine 运行中改完保存，下一次发送立即按新规则执行，不需要重启 engine。语法写坏时按「不限流 + `load_error` 标记」跑是刻意保留的降级语义，`wxlink ratelimit` / `status` 会显示 `load_error`，修正文本后同样下一次发送即恢复限流。

实测验证：

```text
$ wxlink send filehelper "UNLIMITED-1"   # 无配置文件
...
总耗时 2.41 秒（6 条）—— 无任何限制  ✓
```

---

## 三层限制

| 配置项 | 作用 | 典型值 |
|---|---|---|
| `min_interval_secs` | 两条消息之间至少隔多久 | 2~5 秒 |
| `per_target_max` | 每窗口内对**同一会话**最多几条 | 10 |
| `global_max` | 每窗口内**全局**最多几条 | 30 |
| `per_secs` | 统计窗口（秒） | 60 |
| `quiet_hours` | 静音时段 `HH:MM-HH:MM` | `23:00-07:00` |

三层**同时生效**，任何一层超限都拒绝。

---

## 配置示例

把 `rate-limit.toml.example` 复制成 `rate-limit.toml`：

```toml
min_interval_secs = 3
per_target_max = 10
global_max = 30
per_secs = 60
quiet_hours = "23:00-07:00"
```

配置文件位置（优先级从高到低）：

1. `WXLINK_RATE_LIMIT` 环境变量
2. 项目根的 `rate-limit.toml`

---

## 被拒时返回什么

MCP 侧返回结构化信息，调用方可以据此决定等待还是放弃：

```json
{
  "ok": false,
  "code": "rate_limited",
  "reason": "min_interval",
  "message": "发送被限流（min_interval）：距上条消息仅 615 毫秒，要求至少间隔 3.0 秒",
  "retry_after_ms": 2385,
  "retryable": true
}
```

| 字段 | 说明 |
|---|---|
| `reason` | `min_interval` / `per_target` / `global` / `quiet_hours` |
| `retry_after_ms` | 建议等待毫秒数 |
| `retryable` | **0 = 等待也没用**（静音时段），应当直接放弃 |

注意 `quiet_hours` 的 `retry_after_ms` 永远是 0 —— 等到不静音可能要几小时，
重试没有意义。

---

## 实现陷阱：状态必须落盘

第一版把状态放在进程内 `static Mutex<RateState>`，**实测完全失效**：

```text
$ wxlink send filehelper "LIMIT-1"   # 进程 A，状态从零开始
$ wxlink send filehelper "LIMIT-2"   # 进程 B，又是从零开始
```

CLI 每次调用都是独立进程，发完即退，进程内状态根本来不及累积。

早期版本落盘到 `%TEMP%\wxlink-ratelimit.json` 供所有进程共享；现版本主本已迁至持久共享目录 `%LOCALAPPDATA%\WxLink\shared-state\wxlink-ratelimit.json`，`%TEMP%` 同名文件作为镜像与旧版兼容副本同时维护（清 `%TEMP%` 不再清空限流计数）：

```json
{"last_send":1794300431.34,
 "per_target":{"filehelper":[1794300431.34]},
 "global":[1794300431.34]}
```

---

## 第二个陷阱：文件锁差点把工具弄垮

多进程读写同一文件自然想到加锁。第一版用「独占创建 `.lock` 文件」：

```rust
loop {
    if create_new(lock).is_ok() { return }   // 拿到
    if elapsed > 200ms { remove(lock); continue }  // 超时就删锁重试
}
```

**这个模式会死循环：**

```text
A 持锁 -> B 拿不到 -> B 删锁 -> A 的 Drop 也删
  -> B 创建成功 -> C 拿不到 -> C 删锁 -> ...
```

实测把 `cargo test` 卡到 **CPU 空转 240 秒不返回**。
排查了很久，因为现象看起来像死锁（进程不输出、不退出），
实际是纯 CPU 自旋。

### 共享计数的更新规则

现版本由操作系统文件锁管理 `<文件名>.lock`（真实文件如 `wxlink-ratelimit.lock`、`wxlink-llm-quota.lock`）：只读快照获取共享锁（`lock_shared`，并发读者互不排斥）、写事务获取独占锁（`lock`）；句柄关闭由内核释放，绝不使用会死循环的「超时删锁重抢」。锁文件留在磁盘是正常现象，且在 `%TEMP%` 清理白名单豁免之列，运行时不要手动删除或手删 `.json` 计数文件。写者持锁时读者会在锁上等待。

**持久双主本与合并**：默认路径的主本在持久目录 `%LOCALAPPDATA%\WxLink\shared-state\`（`wxlink-ratelimit.json`、`wxlink-llm-quota.json`，可用 `wxlink doctor --paths-only` 查看路径规划），`%TEMP%` 同名文件作为兼容镜像。默认模式固定**先取 `%TEMP%` 锁、再取持久目录锁**；锁内先合并旧文件与持久主本（限流时间戳按微秒多重集合并、配额按当前日/月滚动后取保守合并值与预占并集），先写 `%TEMP%` 镜像再原子替换持久主本（临时文件先设私有 ACL 再 `rename`；变更闭包报告无变更时跳过重写）。限流写事务与合并按实际保留窗口 `max(per_secs, 3600)` 裁剪过期时间戳（而非固定留存 24 小时），避免限流 JSON 随时间无限膨胀。这样旧版进程只写 `%TEMP%` 时新版也不会丢计数，`%TEMP%` 被外部清空后也能从持久主本恢复。

**原子限流预占（`try_reserve`）**：`Service::send`（engine、CLI、独立 bot 共用）与 MCP 外部 UIA 非 dry-run 发送在真正调用发送前，于同一锁内完成「检查限制 + 写入占位时间戳」并返回 `RateReservation` RAII 令牌：

- 确认送达（或超时等结果未知、可能已发出的错误）调用 `keep()` 保留占位，防重发；
- 明确发生在发送前的闸门拒绝或确认未发出的错误（如窗口不存在等零副作用错误）直接 `drop` 回滚时间戳，不占窗口名额；
- `dry_run` 不占发送限流。

**fail-closed 与只读不建文件**：首次使用时文件缺失按零处理；已有计数无法读取或解析时拒绝本次操作（限流返回 `state_unavailable`，配额拒绝模型调用），**绝不覆盖损坏 JSON**。只读查询（`ratelimit::read`/`quota::check`）使用 `create(false)` 只打开已存在的锁文件、不创建新锁或状态文件。状态快照为兼容旧客户端仍会显示默认值并记录警告，不能据此认定用量为零。

---

## 第三个陷阱：CLI 绕过了 Service 层

配好限流后实测**完全没生效**。查了半天发现：

```rust
// cmd_send 原来的实现
fn cmd_send(wxid: &str, text: &str) -> Result<()> {
    wechat::call_payload(..., ipc::Op::Send { ... })?;   // ← 直接调 payload
}
```

`cmd_send` **压根没走 `Service::send`**，所以限流和发送白名单**一个都没生效**。

这是最危险的一类 bug：MCP 侧受保护、CLI 侧不受，
而两边看起来都"正常工作了"。

修复：统一走 `Service::send`。

---

## 自动回复应该怎么配

```toml
# 别让人一眼看出是机器人
min_interval_secs = 3        # 至少隔 3 秒，别秒回

# 别刷屏
per_target_max = 10
global_max = 30
per_secs = 60

# 别在凌晨活动
quiet_hours = "23:00-07:00"
```

调用方的正确姿势：

```text
收到 send 返回 rate_limited：
  retryable = true  -> 等 retry_after_ms 后重试
  retryable = false -> 放弃（静音时段）
```

注意：**不要自己写死一个 sleep 然后假设一定成功**，
要读 `retry_after_ms` —— 它会随当前状态变化。

---

## 已知限制

| 限制 | 说明 |
|---|---|
| 并发检查 | 新版 `Service::send` 与 MCP UIA 走同一锁内原子预占，不会并发穿透窗口上限；只有完全不参与文件锁的外部自写脚本无法被协调。 |
| 状态按 wxid 统计 | 同一会话用昵称或 wxid 发送会正确归并 |
| 重启不重置 | 主本在持久 `%LOCALAPPDATA%\WxLink\shared-state`，清 `%TEMP%` 不会重置；删除持久主本与镜像才会清零 |
| 只有发送受限 | 读消息、查询不受限流影响 |
