# engine（常驻服务）

> 这个进程是**唯一承载写入注入的常驻服务**。读消息、会话发现、监控和 MCP 查询
> 走 engine 内的只读快照后端，不加载 payload DLL，也不需要 RVA/profile；
> 只有发送等写操作才走下面的注入链路。完整边界见[实时只读链路](READONLY.md)。

## 为什么需要它

之前的结构里，每个程序都自己注入微信。三者同时跑会出三个问题，
第三个是致命的：

| 问题 | 后果 |
|---|---|
| 注入次数 ×3 | 每次注入要重新 LoadLibrary 一个 DLL 副本，150~1300ms |
| 各维护一份会话缓存 | GUI 显示的会话列表和 MCP 看到的不一致 |
| **各跑一个监视线程** | **同一条消息被回复三次** |

所以把注入能力收敛到一个进程。

## 进程拓扑

```text
┌────────────┐   ┌────────────┐   ┌────────────┐
│ wxlink-gui │   │ wxlink-cli │   │ AI 客户端   │
└─────┬──────┘   └─────┬──────┘   └─────┬──────┘
      │ 命名管道        │ 命名管道        │ stdio
      └────────┬───────┘                │
               ▼                        ▼
      ┌────────────────┐        ┌──────────────┐
      │ wxlink-engine  │        │ wxlink-mcp   │
      │                │        │ (直连 core)  │
      │ ├ Engine 状态   │        └──────────────┘
      │ ├ 监视线程      │
      │ ├ 自动回复      │
      │ └ 事件广播      │
      └───────┬────────┘
              │ 写入时注入（INJECT_LOCK 串行）；读取走数据库只读快照
              ▼
        Weixin.exe 里的 wxlink_payload.dll
```

## 启动

```powershell
cd target\release
.\wxlink-engine.exe                     # 用默认配置（exe 同目录的 bot-config.toml）
.\wxlink-engine.exe --config 其它.toml  # 指定配置
```

## 调试客户端

engine 是纯服务进程，没有命令行界面。用 `wxlink-ctl` 验证：

```powershell
.\wxlink-ctl.exe ping
.\wxlink-ctl.exe status
.\wxlink-ctl.exe sessions --limit 5
.\wxlink-ctl.exe read --target 小满 --limit 10
.\wxlink-ctl.exe send --target 小满 --text "你好" --dry-run
.\wxlink-ctl.exe bot_set --live
.\wxlink-ctl.exe config_get
```

它只做一件事：发一个请求，把响应 JSON 原样打出来。
**不做参数美化** —— 它是 engine 的体检工具，不是给人日常用的。

## 线程模型

| 线程 | 职责 |
|---|---|
| 主线程 | 持有 Engine 可变状态；每轮最多处理 **32 条**来自容量 **256** 的有界请求通道（`sync_channel`）的请求 + 监控通道（`WatchHub` 按订阅并集盯表、按订阅路由）+ 热重载 + 收新连接 + 版本护栏轮询；串行执行唯一真发内核 `execute_send` 与草稿审批 `bot_approve` |
| accept 线程 | 只调 `ConnectNamedPipe`，把连接送到 channel |
| 连接线程 × N | 每连接读请求、写事件；向主请求通道用 `try_send` 投递，队列满立即回 `server_busy`（带 `retry_after_ms`）而不挂死连接线程（具名 watch 订阅断开时由主线程清理其名下订阅） |
| 交互只读 worker ×2（`read_pool`） | 从容量 32 队列执行 `read` / `read_media` / `search` / `tables` / `contacts` / `moments` / `favorites` / `group_members` / 非刷新 `sessions`，完成后直接向该请求的 `reply` 回包 |
| 批量只读 worker ×1（`read_pool`） | 从容量 2 队列执行 `backup` 与 `sessions(refresh=true)`；与交互读隔离，批量备份/刷新积压时不会把普通 `read`/`ping` 一起拖死 |
| 沙盒试算 worker ×2（`read_pool`） | 从容量 4 队列执行整个 `bot_test`（参数校验、只读历史与图片像素准备、上下文组装与模型调用全部在 worker 完成，不在主线程读图或调模型） |
| 监视线程 | 只读快照轮询微信消息表（零注入），新消息 → 主线程 |
| bot 监督线程（`BotSupervisor`） | 持有 `SessionManager` 纯状态机、连发合并与任务代次作废；不碰 Engine |
| 模型 worker 线程（有界 ≤8） | 只执行阻塞模型 HTTP 请求（经 `LlmRunner` 配额/预占/重试），完成把结果投回监督线程 channel |
| 投递 worker / 请求回执 | bot 候选要真发或入草稿时通过 `ReplyPort` 请求交回主线程执行，结果再回监督线程记账 |

### 为什么 Engine 只归主线程，而 bot 不能在主线程跑模型

Engine 里的白名单与发送治理状态是可变状态，主线程独占它们能保证「GUI 看到的与实际一致」。30 秒会话缓存是只读派生数据，已改为 `Arc<Mutex<SessionCache>>` 与只读 worker 共享（扫描在锁外执行、只在存取快照时短暂加锁），配合共享同一底层后端的 `Service` 克隆（`Service` 内部 `Arc<RwLock<Arc<dyn ReadBackend>>>` 切换后端对所有克隆生效），worker 不必触碰 `Engine` 本体即可安全执行只读查询。

但 LLM 调用动辄 1.5~30 秒。以前 `BotRuntime::handle` 在主循环 `monitor.drain` 回调里同步等模型，结果模型思考期间 GUI 手动发送、急停 bot、审批草稿、`ping` 全部被冻住，积压的消息还会被逐条过时回复。

所以改成**状态与执行分离**：

- **主线程串行写与轻量协调、只读重 I/O 后台化**：主循环处理非阻塞通道收发、状态/白名单查询、串行真发 `execute_send`、草稿审批 `bot_approve` 和广播；`read`/`read_media`/`search`/`tables`/`contacts`/`moments`/`favorites`/`group_members`/`sessions`/`backup`/`bot_test` 交给 `read_pool` 有界工作池。队列满（含 `bot_test` 队列满）时主循环立即通过 `Pending.reply` 回 `server_busy` 错误（`retry_after_ms` 500ms 或 1000ms，见 [GUI-PROTOCOL](GUI-PROTOCOL.md#错误码)），绝不阻塞主线程，客户端按 `retry_after_ms` 退避重试即可；worker 通道若异常断开，`try_dispatch` 仍视为已处理并立即回 `server_busy`，**不回落主线程同步兜底**（慢读回主线程会卡死心跳）；
- **`BotSupervisor` 监督线程跑纯状态机**：连发合并、代次作废（新消息/热重载/停止时作废旧结果）、心情状态迁移都在监督线程内顺序发生；模型 HTTP 放到有上限（最多 8 并发）的 worker 线程执行，完成把结果投回监督线程；
- 主线程与监督线程之间用一次性回包通道通信（投递请求 → 主线程执行 → 回执给监督线程记统计与回声）；停机时先置停止标志、取消模型任务并给排队请求回错，再等已发出的投递回执有界收尾，**绝不互相死锁**。

## 优雅停止、手动停止与安装升级退场

正常停止后台 engine 的三种等价入口（全部走 `Op::Shutdown` 控制协议，不强杀进程）：

- CLI：`wxlink engine stop`（未运行时幂等退出码 0；拒绝停非本运行根/配置的实例；不会强杀）；
- 通用控制客户端：`wxlink-ctl shutdown`（或直接向管道发 `Op::Shutdown`）；
- GUI：顶栏引擎面板（点状态灯展开「引擎与读取控制」）→ **停止后台 engine** → 内嵌二次确认区点 **确认停止后台 engine**。

**安全与清理顺序**：`shutdown` 接受可选 `expected_pid` / `expected_config` / `expected_root`，指定后与实际不符分别返回 `pid_mismatch` / `paths_mismatch` 且不置停机标志。校验通过后先置共享停机标志，主循环把 `shutdown` 成功响应回给请求方后立即退出循环；随后停监视线程，执行 `shutdown_cleanup`（幂等：取消后台导出任务并最多 10 秒 join，让导出线程私有快照后端随析构释放；停止 bot supervisor 最多 3 秒；给残留 `bot_reply_rx` 任务回错；清理后端管理的磁盘明文快照），再 `apply_resident(false)` 卸载自身托管的常驻泵。遇到只读快照仍被句柄占用没删掉的目录，留给私有快照的死 PID 清扫兜底，绝不 `taskkill /F`。

**GUI 手动停止与自动重拉的边界**：GUI 网络 worker 处理 `shutdown` 前先置 `keep_engine_stopped = true` 再发送请求。此后只要后台 engine 未在运行，worker 既不调用 `ensure_engine_with` 自动拉起也不重连管道（普通实时请求立即回 `not_connected` 提示去点重连），避免用户刚停掉后台服务就被 GUI 的崩溃自愈机制拉回来。用户点「重连 engine」（`NetCmd::Reconnect`）会清掉该标志、恢复拉起预算并立即重新拉起/连接 engine。单纯关闭 GUI 窗口仍沿用原设计（后台托管继续运行）。

**`wxlink install --force` 升级闭环**：

1. 暂存新二进制并通过自检、`init_runtime_root` 后，在替换文件前查找镜像路径恰好等于 `<安装目录>/wxlink-engine.exe` 的运行中进程（不误停其它目录的 engine）。
2. 写入最长 180 秒的 `wxlink-engine-launch-pause.json` 暂停标记（阻止外部 `ensure_engine_with` 在升级间隙把 engine 拉回来），向目标进程发送带 `expected_pid` 的 `shutdown` 请求并限时等待退出（绝不强杀）。
3. 替换程序文件、发布新清单后重启新 engine（`CREATE_NO_WINDOW`、传入 `--data-dir <运行根>`，最多等 15 秒管道就绪）；重启失败只记入 `InstallReport.warnings` 并保留安装成功结果与明确提示，安装器离开作用域时若还没显式重启则由 `InstallEngineGuard` Drop 兜底恢复启动。
4. 若被升级的旧 engine 是不支持 `shutdown` 的旧版本，安装器不会强杀它，而是返回明确中文错误提示用户先手动正常退出一次旧 engine（或执行一次旧版可用的停止方式）后再升级。首次从旧版升级完成后，后续版本间升级即可全自动优雅退场。

## 踩过的坑：accept 不能放在主循环里

第一版长这样：

```rust
loop {
    处理请求队列();
    处理消息队列();
    检查配置变化();
    let conn = srv.accept()?;   // ← 问题在这
    spawn_client(conn);
}
```

`ConnectNamedPipe` 是**无限阻塞**的，没有客户端时永远不返回。
于是循环第一次走到 accept 就卡死，上面三步永远执行不到。

**症状**：客户端连上了、发了请求、没有任何响应、也不报错，测试挂到超时。

修法：

```rust
let conn_rx = srv.accept_loop();   // 独立线程不停 accept
loop {
    处理请求队列();
    处理消息队列();
    match conn_rx.recv_timeout(Duration::from_millis(50)) {
        Ok(Ok(conn)) => spawn_client(conn),
        _ => {}   // 超时 = 没有新连接，正常
    }
}
```

## 监控由 engine 统一管理

**这是 engine 存在的核心理由之一。**

`watch_set` 协议请求会真正启停引擎侧的监视线程。

### 踩过的坑：只改状态不启线程

第一版 `Engine::watch_set` 是这样：

```rust
pub fn watch_set(&mut self, running: bool, targets: Vec<String>) -> Result<Value, WxError> {
    self.watch.running = running;
    self.watch.targets = targets;
    Ok(json!({ "ok": true, "running": self.watch.running }))
}
```

客户端收到 `running: true`，以为监控启动了。
**实际根本没有线程在跑 —— 一条消息都收不到。**

界面显示完全正常，日志也没有任何错误。
这种「报告成功但什么都没做」是最难查的一类 bug。

### 正确做法

Engine 发命令给 main，由 main 真正 spawn/stop：

```rust
// Engine 侧（不持有线程，只发意图）
pub enum WatchCmd {
    Restart(Vec<String>),
}
engine.watch_set(...) -> tx.send(WatchCmd::Restart(targets))

// main 侧（真正管理线程）
while let Ok(cmd) = watch_cmd_rx.try_recv() {
    match cmd {
        WatchCmd::Restart(targets) => restart_watch(&mut watch_session, &targets, watch_tx.clone()),
    }
}
```

### 为什么不在 Engine 里直接持有 WatchSession

`stop()` 要等最多 3 秒。如果 Engine 在 `&mut self` 方法里 stop 一个线程，
整个 engine 会卡住 3 秒，其他请求全部排队。
发命令是非阻塞的。

## 只读链路（2026-12-24）

`Service::call` 把 `Discover`、`Sql`、`SqlBatch`、`DumpTable` 分流到
`live_read::LiveReadBackend`。engine 的会话列表、`read`、`search`、监控和 MCP
查询复用同一个只读后端（主循环通过 `Engine::read_service` 把服务交给监控）；
`send`、草稿审批仍用原 payload 路径。默认 `status.read` 返回
`{"mode":"readonly_snapshot","injects":false,"stats":null}`，与表示写入依赖的
`payload` / `injector` 分开。

2026-12-24 增加显式实验入口：只有启动环境精确设置 `WXLINK_READ_BACKEND=resident_payload`，`Engine::new` 才把服务换成常驻 payload 读取后端；未设置、其他值或拼错都保持快照。还需要配置 `resident=true`（或预先 `resident on`），否则读取会报未启用，不会偷偷单次注入；不会从快照失败自动降级，也不会反向回退。此时 `read` 为 `{"mode":"payload_resident_experimental","injects":true,"stats":{...}}`，统计是 engine 进程内的逻辑请求、底层尝试、重试分类与恢复/耗尽、注入次数、warm 复用、degraded、耗时；常驻泵在常驻开关开启期间持续驻留（2026-12-24 起不再空闲 30 秒自动卸载），显式关闭开关或退出 engine 时才卸载。仅影响实时读，发送/审批仍按原治理。**实测结论：性能有优势但 15 分钟真实轮询仍偶发 read/watch 失败，额外重查询伴随微信崩溃，不推荐正式启用，也不要在真实登录微信上复现压力。** 后续实验只读新增忙库有界等待、SEH 后丢句柄缓存并最多复核一次、取消周期强制重扫；有合成测试。M19 仅在已登录真实微信上短时验证了直达CLI的正常路径和常驻生命周期，没有触发忙库/SEH恢复分支，也没有重跑engine长soak，不能视为已稳定。详见 [常驻 payload 读取实验](RESIDENT-READ-EXPERIMENT.md)。

同机 4.2.1.57 最终发布版冒烟（5 个 `Weixin` 全程 `Responding=True`，没有加载
`wxlink_payload.dll`）：同一 engine 进程首次 `read`（冷缓存）墙钟 **4.95s**，
第二次 **251ms**（都含 ctl 进程启动）；`sessions --limit 3 --refresh` 内部
**588ms**（墙钟 743ms，646 张表）；`status` 墙钟在此前同版本发布构建上为 92ms。
CLI 单次命令每次都在自己的进程里重建快照：`sessions 1` 墙钟 5.89s（内部
5.5s），`read ... 5` 墙钟 4.47s。常驻 engine 才享受热复用。

之后加入 WAL 增量回放：主库不变、WAL 只是追加且已提交前缀的盐和 SHA-256
摘要匹配时，只解密新增提交帧。无查询借用旧快照就原地写回，有借用或数据库
缩短时复制到新一代；WAL 重置、checkpoint、变短或任一校验失败都回退整库重建。
发布配置、184MB 合成主库上，整库刷新 745ms，原地增量刷新 13.8ms，借用时复制
增量 55.4ms；查询最近 30 条约 264～275ms，说明剩余热延迟主要来自源库没有
`create_time` 索引的查询扫描。详见[实时只读链路](READONLY.md#wal-增量回放)。

## 常驻状态与空闲自动卸载（2026-12-24）

`status.resident` 返回 `enabled`（开关）、`alive`（心跳是否新鲜）、`loaded`（模块是否真在进程里）和 `state`（GUI 直接显示的一句话）。2026-12-24 起常驻不再空闲 30 秒自动卸载：开启后持续驻留，直到显式关闭开关、`resident=false` 热重载或正常退出 engine 才走 `FreeLibraryAndExitThread` 卸干净。因此 `enabled=true, alive=false, loaded=false` 只在刚开启未预热或微信刚重启后出现，下一次真发会预热注入并驻留；`alive=false, loaded=true` 才表示心跳停了但模块还留着。engine 托管常驻带宿主进程句柄看门狗（`wxlink-resident-owner.json` 记录 engine PID）：engine 无论正常退出、被强杀还是崩溃，payload 泵都会在最多约 250ms 内通过句柄信号感知并自动卸载自己，不留孤儿模块。另外 GUI/engine `send` 真发默认自动开启常驻（见 `GUI-PROTOCOL.md` 的 `send` 节）。MCP 的 `wx_status` 转发同一份状态，字段为追加兼容。

`apply_resident(true)` 与 `wxlink resident on` 的预热通过 `Service::prewarm_resident()` 直走 payload 的 `SELECT 1`；不能再调用 `Service::sql`，因为普通 SQL 已被分流到零注入快照。只读 `wxlink read/sessions/watch` 本身仍不会触发常驻 payload。

详细实施与 4.2.1.57 的实测见 [常驻注入的 8.11 节](RESIDENT-INJECTION-FEASIBILITY.md#811-空闲自动卸载与按需再注入2026-12-24)。

## 历史注入实测（解耦前，保留作对照）

在真实微信（4.2.0.52，pid 34260）上验证：

| 操作 | 耗时 | 说明 |
|---|---|---|
| `ping` | <1ms | 不碰微信 |
| `status` | ~5ms | 只读进程信息，不注入 |
| `sessions`（首次） | 2222ms | 579 张表，5 次注入 |
| `sessions`（缓存命中） | <1ms | 30 秒 TTL |
| `read` | ~900ms | 1 次注入 |

注入后微信 5 个进程全部 Responding=True，主进程 handle 数正常。

## 配置

engine 读的配置和 `wxlink-bot` 完全相同（`bot-config.toml`）——
因为两者用同一个 lib 里的同一份 `BotConfig`。

配置文件改了会自动热重载：`targets` 变化只更新 `WatchHub` 的 bot 订阅（底层监控按所有订阅并集调整并保留游标），`resident` 独立应用；通过 `config_set` 保存的配置立即应用一次并同步文件指纹基线，不会二次重复重载。
**配置写错不会停服务**，bot 规则参数继续用旧配置跑（`resident` 等宿主开关不受影响）—— 用户可能存了个半成品。另支持可选 `base_rev` 乐观并发保护，防止多个客户端互相覆盖刚改过的配置。

## 环境变量

| 变量 | 作用 |
|---|---|
| `WXLINK_TEST_PIPE` | 覆盖管道名（测试用，避免和真实 engine 抢名字） |

## 已知限制

- **engine 单实例靠管道名检测**（`probe_existing`）：同一管道上已有 engine 响应时，新启动的 engine 会打印「已有一个 wxlink-engine 在运行」并以退出码 0 正常退出（表示需求已被满足）；测试通过 `WXLINK_TEST_PIPE` 使用独立管道互不干扰。
- **bot 运行互斥另有跨进程命名租约**：`wxlink-bot-runtime.json` 持久化 `enabled`/`live`，手动停止后重启 engine 不会自动把 bot 拉回 live；engine bot 与独立 `wxlink-bot` 用命名互斥锁双向防双开（后到者报 `bot_runner_busy`），避免两个进程同时回复同一消息。
  这个不优雅，但对「用户自己启动两次」这种场景够用了。
- 会话缓存 30 秒 TTL。新消息来了会通过 `touch` 更新对应那一行，
  但**新会话**要等下一次全量扫描才出现。
