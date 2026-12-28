# 控制协议（Ctrl Protocol v1）

> 这份文档是 **GUI 和 engine 之间的契约**。
> 两边可以独立开发，只要都按这里写的形状收发。

线上格式、帧编码在 `wxlink-ipc` 里实现（`frame.rs` / `proto.rs`），
这里只规定**每种 op 的参数和返回数据长什么样**。

## 信封

请求：

```json
{ "id": 7, "v": 1, "op": "read", "target": "小满", "limit": 30 }
```

- `id` 从 1 开始自增，**永不为 0**（0 保留给事件）
- `v` 是协议版本，engine 校验；不匹配立刻报错
- `op` 之后的字段全部平铺（`#[serde(flatten)]`）

响应：

```json
{ "id": 7, "ok": true,  "data": { ... } }
{ "id": 7, "ok": false, "error": { "code": "not_running", "message": "微信未运行" } }
```

事件（服务端主动推，id 恒为 0）：

```json
{ "id": 0, "event": "message", "data": { ... } }
```

## 错误码

| code | 含义 | GUI 该怎么显示 |
|---|---|---|
| `not_running` | 微信没开 | 顶部黄条提示，不禁用界面 |
| `not_responding` | 微信卡死 | 红色提示 + 建议重启微信 |
| `rate_limited` | 触发限流 | 显示倒计时（用 `retry_after_ms`）|
| `server_busy` | 后台只读/试算队列或主请求队列已满（背压保护，未执行该请求） | 保持连接，按 `retry_after_ms`（通常 500~1000ms）退避后重试，不要立即紧循环重发 |
| `not_allowed` | 不在白名单 | 提示去配置白名单 |
| `send_paused` | 版本护栏暂停发送（Weixin.dll 变化 / profile 未验证） | 显示错误原文与处理建议，引导运行 `wxlink doctor` / `wxlink adapt` |
| `bad_params` | 参数不合法（旧版 engine 收到未知 op 也走此码） | 界面 bug，记日志 |
| `group_not_found` | `group_members` 指定的群 wxid 或群名在快照 `chat_room` 中找不到 | 提示先用 `contacts(kind="group")` 查群 wxid，不拿空列表冒充成功 |
| `snapshot_unavailable` | 零注入只读快照不可用（找不到源库、库尚未被微信打开导致无密钥、快照复制/HMAC 失败等） | 展示 message 原文（含打开微信对应页面/稍后重试等下一步提示），可退避重试；绝不自动改走注入 |
| `schema_invalid` | 目标库表结构不符合已知 schema（缺表或缺必需列） | 显示原文与当前微信版本不受支持的可能，提示反馈版本号；不重试轰炸 |
| `database_error` | 扩展库 SQL 查询、XML 解析以外的底层数据库/IO 读取失败或明文文件损坏 | 显示原文，建议稍后重试或运行 `wxlink doctor` |
| `pid_mismatch` | shutdown 指定 PID 与当前 engine 不符 | 重新探测目标实例，不要强杀 |
| `paths_mismatch` | shutdown 指定配置/运行根与当前 engine 不符 | 核对 `--data-dir` 或 `--config` 后重试 |
| `proto_mismatch` | 版本不一致 | 提示重装/重启 |
| `timeout` | 注入超时 | 可重试 |
| `access_denied` | 访问控制策略拒绝该主体执行此能力（或 `config_set` 试图放宽白名单/安全开关而主体无 `change_policy`） | 展示 message 原文，引导本机用户在 GUI「配置 → 访问控制」开启或本机 CLI 调整；MCP 工具对应返回 `isError=true` |
| `access_policy_broken` | 策略文件 `access-policy.toml` 存在但解析失败，安全模式下拒绝写/导出/发送/注入/改策略类操作 | 显示解析错误与文件路径，允许只读查询与 `config_set` 修复配置，修好后立即恢复 |
| `resident_disabled` | `read_mode_set` 试图切到「常驻开关关闭的注入读取」（`resident: false` 或常驻未开且未传 `resident: true`） | 展示 message 原文，提示勾选「同时开启常驻注入」或先切回解密读取；后端与常驻开关均未被修改 |
| `payload_unavailable` | `read_mode_set` 切到 `resident_payload` 时找不到 `wxlink_payload.dll` 或 `inject.exe` | 展示 message 原文（含具体缺失路径），引导重新安装/编译完整产物；后端与常驻开关均未修改 |
| `internal` | 其他（含策略文件读写 IO 失败） | 显示原文 |

---

## ping

不注入、不碰微信。用来判断 engine 活着。

默认无参数。GUI 显式选择路径时，附加 `expected_config`（配置文件绝对路径）或 `expected_root`（运行根目录绝对路径），二选一。`--use-runtime` 由 GUI 解析成绝对根目录，重连沿用首次选择。

带路径的请求在返回数据中增加布尔值 `paths_match`。指定配置时仅匹配未启用运行目录且配置路径相同的 Engine；指定根目录时仅匹配启用同一运行根目录的 Engine。响应不回传路径。显式选择时 GUI 仅接受 `true`，缺少字段的旧版 Engine 或路径不符均保持断开。普通无参握手继续兼容 v1。

返回：

```json
{ "ok": true, "pong": true, "version": "0.1.0", "proto": 1, "uptime_secs": 42 }
```

## shutdown

优雅停止后台 engine。`injects=false`、`writes_wechat=false`、`is_long_running=false`：本请求只校验参数并设置停机标志，**先返回成功响应**，主循环随后立即跳出，按顺序停止监视线程、取消并有界等待后台导出线程、停止 bot 监督器、卸载本进程托管的常驻 DLL、清理只读明文快照目录。若进程被 `taskkill /F` 或崩溃强杀，遗留的 `wxlink-read-<pid>-*` 由后续启动时的死 PID 句柄清扫兜底回收。

协议仍为 v1 的增量操作：新版客户端发往不支持 `shutdown` 的旧版 engine 时会收到 `bad_params`（`未知操作: shutdown`），调用方须按提示手动停止旧进程，不得盲目强杀其它实例。

参数均可选，用于防误停：
- `expected_pid`（整数）：不等于当前 engine PID 时返回 `pid_mismatch`，不置停机标志。
- `expected_root`（字符串）：要求当前 engine 的 Runtime 运行根与该路径规范化后一致，否则返回 `paths_mismatch`。
- `expected_config`（字符串）：要求当前 engine 配置文件路径与该路径规范化后一致，否则返回 `paths_mismatch`。
- `reason`（字符串）：停机原因，最多保留 64 字符，缺省 `"client_request"`。

`shutdown` 参数示例：

```json
{ "id": 90, "v": 1, "op": "shutdown", "expected_pid": 42584, "reason": "upgrade" }
```

`shutdown` 返回示例：

```json
{ "ok": true, "stopping": true, "pid": 42584, "reason": "upgrade" }
```

对应 CLI：`wxlink engine stop [--data-dir <目录> | --config <文件>]`（幂等，engine 未运行时退出码 0）或调试端 `wxlink-ctl shutdown [--expected-pid <PID>]`。导出版安装器在 `--force` 替换前使用同一协议退场。

## status

整体状态。只读进程/文件与模块信息，**不注入**，也不碰微信数据库。

参数：无

返回：

```json
{
  "ok": true,
  "wechat": {
    "running": true,
    "pid": 12345,
    "responding": true,
    "threads": 88,
    "memory_mb": 3200.5,
    "process_count": 5,
    "version_dir": "4.2.0.52"
  },
  "wechat_error": null,
  "payload":   { "path": "...", "ready": true },
  "injector":  { "path": "...", "ready": true, "mode": "standard", "mode_source": "config" },
  "resident":  { "enabled": true, "alive": true, "loaded": true, "instance_mode": "standard", "state": "常驻中：注入一次持续服务" },
  "read":      { "mode": "readonly_snapshot", "injects": false, "stats": null },
  "bot":  {
    "running": true,
    "live": true,
    "received": 12,
    "sent": 10,
    "skipped": 2,
    "failed": 0
  },
  "watch": { "running": true, "targets": ["wxid_xxx"], "seen": 40 },
  "dll_guard": {
    "paused": false,
    "code": null,
    "reason": null,
    "guidance": null,
    "profile": { "version": "4.2.1.57", "verified": true, "send_ready": true },
    "dll": { "pid": 12345, "path": "...", "size": 11900976, "modified": 1760000000, "sha256_prefix": "854C90A8A22" },
    "last_change": null
  },
  "rate_limit": {
    "enabled": true,
    "min_interval_secs": 2,
    "per_target_max": 10,
    "global_max": null,
    "per_secs": 60,
    "quiet_hours": null,
    "load_error": null,
    "last_send_ago_secs": 8,
    "global_recent": 1,
    "targets_tracked": 1,
    "state_path": "..." + B + B + "wxlink-ratelimit.json"
  },
  "sessions_cached": true,
  "sessions_age_secs": 12,
  "clients": 2
}
```

`resident.enabled` 是用户意图（开关文件）；`alive` 是泵线程心跳是否新鲜；`loaded` 是模块当前是否真的在微信进程里。2026-12-24 起常驻**取消空闲自动卸载**（不再空闲 30 秒自动退出），开启后 DLL 持续驻留直到显式关闭开关、`resident=false` 热重载或 engine 正常退出卸载。因此 `enabled=true, alive=false, loaded=false` 只在「刚开启尚未预热/微信刚重启后尚未再次发送」时出现，下一次真发会自动预热注入一次并驻留，不是故障。`alive=false, loaded=true` 才表示模块残留但心跳已停。engine 托管的常驻会写入 `wxlink-resident-owner.json`（`{"pid": engine_pid}`）并由 payload 泵启动时 `OpenProcess(SYNCHRONIZE)` 持有宿主进程句柄做存活看门狗：**engine 正常退出、被强杀或崩溃时，内核进程句柄立即变为有信号状态，泵在每轮最多 250ms 醒来时发现句柄触发，自动走统一干净卸载路径（停并 join 心跳与看门狗线程 → 删心跳 → `FreeLibraryAndExitThread`）**，不会成为无人管的孤儿驻留；启动前发现 owner 已死也会直接拒绝进入泵循环立即自卸。无 `owner.json` 的非托管常驻（如 CLI `resident on`，会主动删除 owner 文件）不受 engine 看门狗约束。engine 重启 `apply_resident(true)` 若发现旧 owner PID 已死（孤儿记录），会先主动 `shutdown_resident` 清理旧实例再绑定本进程 PID 重新预热，避免复用将死旧泵踩 3 秒降级窗口。`state` 是 engine 给出的可读结论；旧版没有 `loaded` 字段，消费方应按可选布尔兼容。

**注入方式字段（追加字段，2026-12-26）**：
- `injector.mode`：`"standard"`（`CreateRemoteThread + LoadLibraryW`，模块表可见）或 `"reflective"`（手工映射 PE，不进 PEB 模块表，进程内只剩 4KB 共享只读代码页）。
- `injector.mode_source`：当前生效值的来源，`"env"`（环境变量 `WXLINK_INJECT_MODE` 显式覆盖）> `"config"`（`bot-config.toml` 顶层 `inject_mode`，engine 启动/热重载时写入）> `"default"`（未指定 = standard）。
- `resident.instance_mode`：微信进程里**当前驻留实例**实际使用的加载方式（`"standard"` / `"reflective"`，没有驻留实例时 `null`）。配置改了 `inject_mode` 后 engine 会先卸载旧常驻实例再按新方式重注；`instance_mode` 与 `injector.mode` 不一致只会在卸载/重注的瞬时或 engine 没在跑时出现。反射实例没有模块表记录，`loaded` 由反射存活标记 `%TEMP%\wxlink-resident-reflect-<pid>.json` 计入。
- 这三个都是追加字段：老 engine 不返回时 GUI 按空串/`None` 处理，不显示注入方式行，也不编造实例方式。

`read.mode` 默认 `readonly_snapshot`、`injects=false`、`stats=null`。只有以 `WXLINK_READ_BACKEND=resident_payload` 实验启动 engine 或运行期显式调用 `read_mode_set` 才变为 `payload_resident_experimental`、`injects=true`、`stats` 为计数对象（`requests/succeeded/failed/attempts/retries/recovered_by_retry/busy_retries/seh_retries/retry_exhausted/injections/warm_reuses/degraded_calls/total_ms/max_ms/last_ms`）。`read` 还可能附带可选字段 `available_modes`（如 `["readonly_snapshot","resident_payload"]`）与 `resident_enabled`（布尔，常驻开关文件是否存在；在单测或 `WXLINK_TEST_PIPE` 隔离模式下若执行过 `read_mode_set` 改常驻，则反映 engine 内存模拟值，此时 `status.resident.state` 会注明「隔离测试模式」，不读写真实开关文件）。`requests` 是逻辑读取，`attempts` 含内部有界重试；忙库最多再等三次，SEH 后 payload 丢缓存且最多复核一次，均只用于四个幂等只读 Op。`stats`、新计数键、`available_modes`、`resident_enabled` 与 `loaded` 都是追加字段，旧消费方可忽略；`stats` 只反映本 engine 进程，不是全局注入次数。该实验后端旧soak实测偶发失败；M19仅短时真机验证CLI直达的正常路径和生命周期，新增恢复/重试分支仍只有合成测试证据。UI/调用方不应把它显示为稳定或推荐模式；出现失败时看 `failed`/`retry_exhausted`，不要自动切回或重试写操作。

### 字段类型约定（这里出过错，务必遵守）

| 字段 | 类型 | 说明 |
|---|---|---|
| `wechat` | object 或 **null** | 没在跑时是 null，客户端必须能处理 |
| `wechat_error` | string 或 null | `wechat` 为 null 时的原因 |
| `rate_limit.min_interval_secs` | 整数或 **null** | 未配置该项限流时是 null；配置后是整数（底层 f64 四舍五入） |
| `rate_limit.per_secs` | **整数** | 同上 |
| `rate_limit.per_target_max` | 整数或 **null** | 未配置单目标窗口上限时是 null |
| `rate_limit.global_max` | 整数或 null | 没配置就是 null |
| `rate_limit.quiet_hours` | string 或 null | 形如 `23:00-08:00` |
| `bot.*` | **总是全字段** | bot 没跑时也返回全部字段，只是数值为 0 |
| `clients` | 整数 | 当前连接数（诊断用） |
| `dll_guard` | object，**总是全字段** | 版本护栏状态；未暂停时 `code/reason/guidance` 为 null，`profile/dll` 可能是 null |

注意：限流关闭（`enabled=false`，即四项限流参数都没配）时，`min_interval_secs`、`per_target_max`、`global_max` 实际都会发 `null`；只配了静音时段或全局上限时，`enabled=true` 但前两项也可以是 `null`。客户端若用 Rust `serde` 解析，**非 `Option` 数值字段加 `#[serde(default)]` 只能补“缺失键”，接不住显式 `null`**（会报 `invalid type: null, expected u64` 并导致整个 `StatusData` 解析失败、顶栏误报“微信未运行”）。因此这三个限流字段在客户端必须是 `Option<整数>`。engine 的契约测试已锁定它们只允许“整数或 null”。

### `dll_guard` 版本护栏

engine 每秒比对当前 `Weixin.dll` 的指纹（pid/路径/大小/mtime，变化时才重算 SHA256）。
如果微信自动升级到没有匹配 profile 的版本、或命中的 profile 尚未真机验证
（`[global].verified = false`）、或读取 profiles 失败，就会进入暂停：

- 版本护栏只拦截**真实写入微信的发送**：`send`（非 dry-run）、自动回复的 live 真发投递、
  草稿 `bot_approve` 都返回（或在 decision 事件里以 `failed` 报告）错误码 `send_paused`，
  `message` / `reason` 里同时带原因和处理建议；
- `bot_set(running=true)` **不再被版本护栏拒绝**：允许启动 dry-run（`live=false`）与草稿模式
  供排查上下文和审阅候选；暂停期间 dry-run 与草稿仍正常生成（都不注入、不发微信），
  live 真发一律被统一真发内核拦截；
- `send` 的 `dry_run=true` 是手动发送预检（只解析目标与查白名单，不调模型、不注入），与自动回复的
  `dry_run` 动作（已生成候选回复但未真发）是两个不同概念；
- `status.dll_guard` 持续给出 `code / reason / guidance` 供界面提示。

`code` 取值：`version_unmatched`（没有匹配 profile）、`profile_unverified`
（profile 未真机验证）、`profile_incomplete`（缺发送偏移）、`profiles_unavailable`
（profiles 读取失败）、`weixin_dll_missing`（微信在跑但定位不到 Weixin.dll）。
恢复方式：按 `guidance` 用 `wxlink doctor` / `wxlink adapt` 处理后重启 engine，
或把微信切回已验证版本。契约测试：`status_contract_has_all_sections_gui_needs`。

### 踩过的坑一：浮点数让客户端解析失败

第一版 engine 直接把 f64 序列化出去，得到 `2.0`。GUI 按这份文档
（写的是整数）严格解析，报：

```text
invalid type: floating point 2.0, expected u64
```

**这类错误单元测试各自都通过，只有真机联调才暴露。**
现在 engine 侧统一转整数，并加了契约测试守着
（`rate_limit_fields_are_integers_not_floats`）。

### 踩过的坑二：运行时计数不要嵌套

第一版把限流运行时状态放在 `rate_limit.state` 子对象里。
文档写的是平铺在 `rate_limit` 顶层，于是客户端按文档取 `global_recent`
拿到的是 null —— 不报错，界面上就是空的。

现在**平铺**。这些字段回答的是「限流器现在什么状态」，和
「配置是什么」是同一件事的两面，分两层只会多一处解包、
多一个文档与实现分叉的机会。

契约测试：`rate_limit_runtime_counters_are_flat_not_nested`。

`load_error` 非 null 表示 `rate-limit.toml` 解析失败、**当前完全不限流** ——
GUI 必须显示这个警告，不能默默忽略。

## engine_refresh

重新读取微信进程状态并清理读取缓存。供顶栏指示灯展开面板里的「重新读取进程与缓存」调用。

参数：无。

行为（**自身不执行任何 SQL、不加载 payload、不注入微信**）：

1. 重新枚举 `Weixin` 进程（拿最新 pid 列表、响应状态、线程数、内存、版本目录）。
2. 强制刷新 `dll_guard` 版本护栏快照（重新核对 `Weixin.dll` 与 profile）。
3. 调用当前读取后端的快照缓存失效（`readonly_snapshot` 下丢弃已解密明文缓存并清理临时文件；正在被执行的查询借用着旧快照时，旧文件延后到该查询释放后再删除，不会读到被删一半的库）。已验证的内存密钥保留，避免每次全量重扫微信内存。
4. 清空会话缓存（`sessions_cached=false`），下次 `sessions` 自然重扫。

返回：

```json
{
  "ok": true,
  "wechat_count": 5,
  "wechat_pids": [26884, 26900, 27001, 27112, 27230],
  "snapshot_cache_invalidated": true,
  "sessions_cache_cleared": true,
  "cost_ms": 18,
  "status": { "wechat": { "running": true }, "read": { "mode": "readonly_snapshot", "injects": false } }
}
```

`status` 字段内嵌一次完整的 `status` 响应（与 `status` op 完全同形），客户端解析后可直接刷新顶栏，无需再发一次 `status`。`wechat_pids` 是本次枚举到的全部微信进程 pid 列表。

错误：`internal`（状态采集异常时，极少发生；进程枚举失败不会报错，只把 `wechat_count=0` 与 `wechat_error` 返回）。

## read_mode_set

运行时在两种实时读取后端之间切换。**不重启 engine 进程**；**切换本身不立即注入也不执行 SQL**，真正的按需注入发生在切换后的下一次 `read`/`sessions`/`watch` 查询。

参数：

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `mode` | string | 是 | `"readonly_snapshot"`（本地快照解密读取，零注入，推荐默认）或 `"resident_payload"`（常驻 payload 注入读取实验，会注入微信 DLL） |
| `resident` | bool | 否 | 是否同时修改常驻开关文件（`%TEMP%\wxlink-resident.on`）。切到 `resident_payload` 时若传 `true` 会一并开启常驻开关（否则后端会拒绝在未开常驻时查询）；切回 `readonly_snapshot` 时不传则保持用户原常驻设置不变。 |

规则：

- 未知 `mode` 返回 `bad_params`，当前后端不变。
- 切到 `resident_payload` 的前置检查全部在写开关与改后端**之前**完成，任一失败都保持原读取方式与常驻开关不变：
  - `wxlink_payload.dll` 与 `inject.exe` 必须都存在，缺失返回 `payload_unavailable`（`message` 列出具体路径与「找不到」原因）。
  - `resident: false`（要求同时关常驻）一律拒绝返回 `resident_disabled`——注入读取后端要求常驻开关开启，切进「常驻关闭的注入读取」会导致每次查询都报 `resident_payload 读取未启用`。
  - 非隔离运行环境下还要求：微信主进程在运行（否则 `not_running`），且变更后的常驻开关为开（即 `resident: true`，或 `resident` 未传且当前常驻已开；否则 `resident_disabled`）。
- `resident: true` 开启常驻时只写开关文件与 owner 身份文件（绑定当前 engine PID），**切换本身不预热注入、不执行 SQL**，首次实际查询再按需加载泵线程。切到注入读取后，手动查询、显式读取测试以及运行中的监控/watch 查询都会使用注入后端（`Service` 克隆共享激活后端槽位），客户端文案须如实说明这一点。
- 切回 `readonly_snapshot` 始终允许且立即生效（切回默认解密快照后端，保留其已验证密钥）；`resident` 省略时不改常驻开关，`Some(on)` 时同步改常驻开关。
- 隔离环境（单测 `cfg(test)` 或设置了 `WXLINK_TEST_PIPE`）下，`resident` 改动**只写入本 engine 进程内的模拟开关字段**（`status.resident.enabled` / `status.read.resident_enabled` 如实反映该模拟值，`status.resident.state` 注明为隔离测试模拟），**绝不写/删真实 `%TEMP%\wxlink-resident.on`、`resident-owner.json` 或心跳文件**。
- 读取后端切换只保存在 engine 进程内存中，不写 `bot-config.toml` 的 `resident` 字段；engine 重启后读取后端恢复 `WXLINK_READ_BACKEND` 环境变量或默认 `readonly_snapshot`（常驻开关文件本身仍按原有生命周期管理）。

返回：

```json
{
  "ok": true,
  "mode": "readonly_snapshot",
  "previous_mode": "payload_resident_experimental",
  "changed": true,
  "injects": false,
  "resident": { "enabled": true, "alive": false, "loaded": false, "state": "..." },
  "status": { "read": { "mode": "readonly_snapshot", "injects": false } }
}
```

`status` 同样是完整的 `status` 响应。旧 engine 不认识这两个 op 时会按 v1 规则返回 `bad_params: 未知操作: ...`，新版 GUI 识别该错误后提示「当前 engine 版本过旧，请重启 engine 后再使用读取控制」。

## sessions

会话列表。默认走**零注入只读快照**（不加载 payload；冷快照需复制解密分片为秒级，engine 热快照缓存命中通常为百毫秒级；缓存 TTL 30 秒）。只有显式开启实验性 `resident_payload` 后端时才走常驻注入。

参数：

```json
{ "limit": 30, "include_empty": false, "refresh": false }
```

- `limit` 默认 30，上限 200
- `include_empty` 是否包含从没说过话的表
- `refresh` 强制重扫（用户手动点刷新时用）

返回：

```json
{
  "ok": true,
  "cached": true,
  "age_secs": 12,
  "count": 2,
  "tables_scanned": 579,
  "sessions": [
    {
      "username": "wxid_demopeer",
      "display": "小满",
      "is_group": false,
      "table": "Msg_f0fde2aeaeb5c3e97429823af05ff4c2",
      "last_time": 1731200000,
      "idle_seconds": 120,
      "total": 803,
      "dbs": ["message_0.db"]
    }
  ]
}
```

`idle_seconds` 为 -1 表示从没说过话。

## read

读某个会话的消息。默认走**零注入只读快照**（不加载 payload、不注入；未变化快照直接复用，WAL 增长时按增量回放更新；历史库无 `create_time` 索引时查询本身仍需扫描分库，延迟见[实时只读链路](READONLY.md)）。

参数：

```json
{ "target": "小满", "limit": 30 }
```

`target` 可以是备注/昵称/wxid/群 id/表名。

返回：

```json
{
  "ok": true,
  "target": "小满",
  "wxid": "wxid_demopeer",
  "count": 2,
  "messages": [
    {
      "id": 20245,
      "time": 1731200000,
      "type": 1,
      "type_name": "文本",
      "kind": "text",
      "text": "今天有点累",
      "is_self": false,
      "sender_id": "55",
      "sender": "小满",
      "group_sender": null,
      "db": "message_0.db",
      "parse_error": null
    }
  ]
}
```

### `type` 是 64 位，可能远超 u32

`type` 就是微信的 `local_type`，它是**复合值**（高 32 位存子类型/标志）。

实测到过的值：

| 值 | 含义 |
|---|---|
| 1 | 文本 |
| 3 | 图片 |
| 47 | 表情 |
| 25769803825 | 复合类型（6 * 2^32 + 1） |
| 244813135921 | 引用消息 |
| **317827579953** | 其他复合类型 |

最大值 **317827579953** 需要 **39 位**，`u32` 装不下。

踩过的坑：GUI 的 DTO 把 `type` 声明成 `u32`，解析真实数据时报

```text
read 形状不对: invalid value: integer 244813135921, expected u32
```

**一个畸形 type 会让整个会话的 read 响应解析失败** —— 表现是整个消息区空白，
而错误日志里只有一句「形状不对」，看不出是哪条消息的哪个字段。

规定：**`type` 一律用 `u64`（Rust）/ `i64`（引擎内部）/ JS 的 Number（安全范围内）/
或任何能装下 64 位的类型。不要用 u32 / u16。**

## read_media

按需读取单条消息的媒体内容（图片/表情缩略图或原图，走 `read_pool` 交互只读队列，零注入）。

参数：

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `target` | string | 是 | 会话名 / 备注 / `wxid` / 表名 |
| `db` | string | 否 | 分片库名（如 `message_0.db`），省略时由后端定位 |
| `local_id` | string | 是 | 消息 `local_id` |
| `limit` | int | 否 | 扫描窗口大小，默认 `200`，夹取范围 `1..=500` |

返回：`{ "ok": true, ... }` 媒体字节/data URL 与元信息（具体结构以 `engine.read_media` 为准）。错误：`bad_params` / `not_running` / `server_busy` / `internal`。

## search

跨会话关键词搜索消息（走 `read_pool` 交互只读队列，零注入快照）。

参数：

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `keyword` | string | 是 | 搜索关键词（绝不写入访问审计 `target`） |
| `limit` | int | 否 | 返回上限，默认 `20`，夹取范围 `1..=200` |

返回：`{ "ok": true, ... }` 命中消息列表。错误：`bad_params` / `not_running` / `server_busy` / `internal`。

## send

发消息（默认走常驻复用）。首次开启常驻需要预热注入一次（通常数百毫秒至约 2 秒），之后常驻泵持续驻留，后续发送复用同一泵线程（通常几十毫秒），不再每次 `LoadLibrary` + `FreeLibrary`。

**GUI / 引擎真发强制常驻约定（2026-12-24 起）**：`dry_run=false` 真发在通过 `allow` 白名单与版本护栏后、`svc.send` 之前，engine 会同步把 `bot-config.toml` 顶层 `resident` 持久化为 `true`（保留注释与行尾注释，走 `config_set` 校验/备份/热重载；已为 `true` 则不重复写盘）并立即调用 `apply_resident(true)` 预热使 DLL 进入常驻泵循环，再执行发送——保证第一条消息本身就走常驻复用，绝不先跑一次单次注入再卸载。常驻泵不再空闲自动卸载，只在显式关闭开关、配置改回 `resident=false`、或正常退出 engine 时卸载干净。读取消息仍走零注入快照，不受常驻开关影响。白名单拒绝、护栏暂停（`send_paused`）或 `dry_run=true` 都不会触发常驻开启与预热注入。

版本护栏处于暂停状态时，`dry_run=false` 会直接返回 `send_paused`（不注入、不发送）；
`dry_run=true` 只解析目标，不受护栏拦截（core 自己的版本校验仍会生效）。

参数：

```json
{ "target": "小满", "text": "在的", "dry_run": false }
```

返回：

```json
{ "ok": true, "target": "小满", "wxid": "wxid_xxx", "seq": 20246, "text": "在的" }
```

## bot_set / bot_status

`bot_set` 参数：

```json
{ "running": true, "live": true }
```

- `running` 启停自动回复
- `live` 是否真发（false = dry-run，只产出候选与 decision 事件不真发）
- 版本护栏暂停时**允许** `running=true`（不返回 `send_paused`）；暂停期间 dry-run 与草稿照常生成，只有 live 真发被 `execute_send` 拦截并产出 `action="failed"`（`reason` 带护栏原因与建议）
- 配置里 `draft_mode = true` 时，生成的回复一律进入待审批队列（见下文），优先级高于 live/dry-run
- **启停意图持久化**：运行状态文件 `wxlink-bot-runtime.json` 记录 `{ "enabled": bool, "live": bool }`（兼容旧版仅含 `"live"` 的文件：无 `"enabled"` 字段且 `targets` 非空时沿用一次旧恢复行为）。显式 `bot_set(running=false)` 写入 `enabled=false`；`auto_restore` 只在 `enabled=true` 且配置 `targets` 非空时自动恢复，手动停过的 bot 不会在 engine 重启后被悄悄拉回 live。`live` 参数省略时保持当前值（独立 `wxlink-bot` 的 MCP 入口 `wx_bot_start` 仍按自身契约显式传 `live`）
- **跨进程单运行租约**：engine bot 与独立 `wxlink-bot.exe` 共享同一用户下的 Windows 命名互斥租约。已有独立 bot 持租约时，`bot_set(running=true)` 返回错误码 `bot_runner_busy`（`message` 说明持有者与处理办法），绝不双开导致同一条消息回两遍。engine 本体仍可正常提供读、GUI 与手动发送服务

`bot_status` 参数：无，返回：

```json
{
  "ok": true,
  "running": true,
  "live": true,
  "received": 10,
  "sent": 8,
  "drafted": 0,
  "dry_runs": 0,
  "skipped": 2,
  "failed": 0,
  "drafts_pending": 0,
  "draft_mode": false,
  "llm_enabled": true,
  "llm_disabled_reason": null,
  "context": {
    "tokens": 12480,
    "budget": 150000,
    "percent": 8,
    "history_total": 60,
    "history_full": 8,
    "history_compressed": 20,
    "history_folded": 32,
    "history_truncated": 1,
    "compressed": true
  },
  "muted_targets": [],
  "takeovers": [],
  "source": {
    "watching": true,
    "subscribed_targets": ["wxid_a"],
    "covered_targets": ["wxid_a"],
    "unresolved_tables": [],
    "last_event_at": null
  },
  "llm_metrics": {
    "chat_calls": 8,
    "judge_calls": 4,
    "failures": 1,
    "prompt_tokens": 24500,
    "completion_tokens": 960,
    "cache_hit_tokens": 18000,
    "last_latency_ms": 1720,
    "failover_count": 1,
    "last_failover": "主模型(rate_limit) → 备选模型 backup-model 接管成功",
    "fallback_models": ["backup-model"]
  },
  "billing": {
    "quota": {
      "enabled": true,
      "calls_this_hour": 3,
      "hour_limit": 30,
      "calls_today": 12,
      "day_limit": 200,
      "cost_today": 0.0842,
      "cost_limit": 5.0,
      "month_cost": 1.2088,
      "prompt_tokens_today": 24500,
      "completion_tokens_today": 960,
      "cache_hit_tokens_today": 18000,
      "cache_hit_rate_percent": 73.5,
      "judge_calls_today": 4,
      "judge_cost_today": 0.0031,
      "by_model": {}
    }
  }
}
```

`drafted` 是本次运行中进入待审批队列的数量；`drafts_pending` 是持久化队列当前长度（跨重启保留）；
`draft_mode` 是草稿模式开关（停止时返回当前配置文件顶层 `draft_mode`）；`live` 始终反映当前生效/持久化的
live 开关（即使停止也不硬编码成 `false`）；`context` 在没跑过上下文组装时为 `null`。
`source` **总是返回对象**：`watching` 表示底层监控在跑且 bot 订阅的会话都被当前监控并集覆盖；
`covered_targets` 是当前实际已被监控覆盖的 bot 目标，`unresolved_tables` 是未能规范化解析的目标列表，
用来直接判断「bot 显示 running，但输入源有没有真在盯它的 targets」。
`llm_metrics` 是本进程内累计的模型运行指标（`status` 内嵌的 `bot` 对象同样带此字段）：主回复与心情判断
分开计 `chat_calls` / `judge_calls`；`prompt_tokens` / `completion_tokens` / `cache_hit_tokens` 汇总主模型与所有
备选模型的服务端 `usage`；`failover_count` / `last_failover` 记录主模型失败自动切到备选模型的次数与最近一次
切换说明；未启用 LLM 或未构建出模型执行器时为 `null`，停止 bot 后仍可读到已累计的数值。
`billing` 为可选字段（老版本 engine 可能不返回，客户端按可空处理）：`quota` 是持久化配额与费用台账快照（含今日/本月现金花费、token 与缓存命中率、心情判断分项花费、`by_model` 按模型拆分）。
`status` 内嵌的 `bot` 对象同样带此字段，GUI 随现有状态轮询自动刷新。

## bot_models

拉取模型目录（OpenAI 兼容 `GET {base_url}/models`）或查询模型账户余额（`GET /user/balance`）。
只读 HTTP 查询，**不注入微信、不发送聊天补全请求、不消耗 token 费用**；`writes_wechat=false`，`is_long_running=true`。

- 线上 engine 主循环只做毫秒级参数与配置读取，把 HTTP GET 放到独立 worker 线程（`wxlink-bot-models`）执行，慢端点不会阻塞监控、发消息或 `ping`。
- 参数可显式传 `base_url` / `api_key`（用于配置保存前先试拉）；缺省时读取 engine 当前配置文件 `[llm]` 的 `base_url` / `api_key`。`api_key` 支持 `${ENV}` 环境变量引用，由 engine 在本地展开，绝不在日志或返回值里回显。

`bot_models` 参数示例（拉取模型列表）：

```json
{ "id": 41, "v": 1, "op": "bot_models", "action": "list_models", "base_url": "https://api.deepseek.com/v1", "api_key": "sk-demo", "timeout_secs": 10 }
```

`bot_models` 余额查询参数示例：

```json
{ "id": 42, "v": 1, "op": "bot_models", "action": "balance" }
```

- `action`：`"list_models"`（默认）或 `"balance"`，其它值返回 `bad_params`。
- `timeout_secs`：HTTP 总预算秒数，默认 10，范围 2~30。
- 参数不合法（`base_url` 非 http/https、`action` 未知、`balance` 缺 `api_key` 或 `${ENV}` 未设置）返回 `bad_params`。
- HTTP 网络/鉴权/解析失败返回 `model_query_failed`（错误 `message` 为中文原因且已脱敏 api_key；401/403 提示密钥无效，404 提示检查路径或平台不支持 `/user/balance`）。

`list_models` 成功返回：

```json
{
  "count": 1,
  "models": [
    {
      "id": "deepseek-chat",
      "owned_by": "deepseek",
      "context_length": 65536,
      "max_output_tokens": null,
      "supports_vision_hint": false,
      "price_input": 2.0,
      "price_cache_hit": 0.2,
      "price_output": 3.0,
      "has_builtin_price": true
    }
  ],
  "note": "价格为参考估算价"
}
```

`balance` 成功返回：

```json
{
  "is_available": true,
  "balances": [
    { "currency": "CNY", "total_balance": "48.50", "granted_balance": "10.00", "topped_up_balance": "38.50" }
  ]
}
```

## bot_drafts / bot_approve / bot_reject

`draft_mode` 开启时，自动回复不再直接发送，而是把「收到的消息 + 生成的回复」放入待审批队列。
队列保存在 `bot-config.toml` 同目录的 `bot-drafts.json`（上限 200 条，超出时丢弃最旧的）。

`bot_drafts` 参数：无，返回：

```json
{
  "ok": true,
  "draft_mode": true,
  "count": 1,
  "drafts": [
    {
      "id": 1,
      "target": "wxid_x",
      "table": "Msg_xxx",
      "incoming_text": "今天有点累",
      "reply": "累就先歇会儿，别硬撑。",
      "source": "llm",
      "llm_ms": 1962,
      "created_at": 1731200000
    }
  ]
}
```

`bot_approve` 参数：

```json
{ "draft_id": 1, "edited_text": "可选：批准前改字后的回复正文" }
```

> 参数名是 `draft_id` 而不是 `id`：`Request` 把参数平铺到顶层，顶层 `id` 已是
> 请求序号，同名参数会让请求 JSON 出现重复字段直接失败。客户端请求序号仍放在信封 `id`。

`edited_text` 为**可选字符串**：传入时 `.trim()` 后必须非空（空白串报错且不发送），发送用改后的文本；
省略时发送草稿原 `reply`。

分段草稿的批准行为：当配置 `[segmented_reply].enable = true` 时，多气泡草稿在 `drafts[].reply` 里以换行
`\n` 连接各气泡展示（仍只占队列里一条草稿）。批准（或改字批准）时**先同步发送第一个气泡**（成功返回的 `seq`
为该首气泡序号，`text` 为完整多行文本），**剩余气泡交给后台监督器按打字间隔非阻塞逐条补发**（不在 engine 主线程
sleep，不卡 GUI 请求）；后续每个气泡发送前仍会实时检查 `allow` 白名单、版本护栏与限流。若后续某条气泡失败，
会广播 `action="failed"` 的 `decision` 事件并中止本份草稿的剩余分段；用户手动停止 bot 也会取消尚未发出的分段。
未开启 `[segmented_reply]` 时行为与旧版完全一致（整段 `text` 作为一条消息原样发出，保留换行）。

把指定草稿真正发出去。审批前会先把草稿在磁盘上**原子认领为 `approving`**（防止并发/重复批准双发，
已是 `approving` 的草稿再次批准会返回「正在审批发送中」错误），并走统一真发内核（重新读取配置白名单、
版本护栏、强制常驻复用、发送限流）：
- **只有发送成功才出队删除草稿**，并广播一条带 `draft_id` 和源消息 `db`/`local_id`/`msg_key` 的
  `decision` 事件（`action="replied"`），让各端 GUI 气泡标签从「待审批」同步更新为已发送，同时触发该轮心情/记忆更新；
- **明确的发送失败**会把草稿退回 `pending` 并在 `last_error` 记录原因，可重试或拒绝；
- 若进程在发送途中退出，重启恢复时会把残留的 `approving` 草稿恢复为 `pending` 并写入 `last_error` 警告
  （提示「发送结果未知，可能已发出，重试前请先核对微信聊天记录」），由人工核对后决定，绝不自动重发。

返回：

```json
{ "ok": true, "id": 1, "target": "wxid_x", "wxid": "wxid_x", "seq": 20246, "text": "累就先歇会儿，别硬撑。", "remaining": 0 }
```

这个 op 会真发微信（`writes_wechat = true`），客户端应按慢写操作防连点处理。

`bot_reject` 参数：

```json
{ "draft_id": 1 }
```

丢弃指定草稿，不发送（`approving` 发送途中的草稿拒绝返回错误，防止与正在发送的操作打架）。返回：

```json
{ "ok": true, "id": 1, "rejected": true, "remaining": 0 }
```

审批成功后或拒绝后都会广播对应的 `decision` 更新事件（拒绝广播 `action="rejected"`、`reason` 说明草稿编号），
其他打开的 GUI 客户端据此同步标签。`draft_id` 缺失、不是非负整数或编号不存在时返回错误，不改变队列。

`bot_drafts` 返回的每条草稿除原有字段外还带：`msg_key`（源消息 `db|table|local_id`）、`source_conversation`、
`speaker_id`/`speaker_name`、`trigger_texts`（本批触发原文列表）、`status`（`"pending"`/`"approving"`）、
`last_error`（上次失败原因或孤儿核对警告）、`newer_incoming_count`（草稿生成后该源会话新来的对方消息数，读不到时给 `0`）
和 `stale`（`newer_incoming_count >= 3` 或草稿年龄 ≥600 秒时为 `true`，仅提示不阻止审批）。

### `context` 字段

最近一次 LLM 请求的上下文用量。**没跑过消息时是 `null`**（不是 0 ——
0 会被界面显示成「用了 0 token」，那是错的）。

| 字段 | 含义 |
|---|---|
| `tokens` | 本次请求的估算 token 数 |
| `budget` | 预算上限（最大 150000） |
| `percent` | 占用百分比 |
| `history_total` | 从库里读出的候选历史条数 |
| `history_full` | 原文完整带上的条数 |
| `history_compressed` | 被截断后带上的条数 |
| `history_folded` | 折叠成计数（没带上）的条数 |
| `compressed` | 上两项任一 > 0 |

客户端必须容忍 `context: null`（bot 没跑、或还没处理过消息）。
详见 [上下文管理](CONTEXT-WINDOW.md)。除表中字段外，`context` 还包含可选整数 `history_truncated`
（真的被截短了字符的背景条数）与 `output_reserve`（为模型生成预留的 token 数）；客户端 `serde` 解析请加默认值。

## bot_test / bot_mute / bot_mood

### `bot_test`（沙盒试算，绝不向微信发消息）

参数：

```json
{ "text": "在吗", "target": "wxid_friend", "sender": "wxid_friend", "is_group": false, "mode": "context_only", "include_images": false }
```

- `text`（必填字符串，非空）：模拟对方发来的文本；为空字符串报错。
- `target`（可选字符串）：目标会话 wxid / 群 id。给了 `target` 时总是尝试通过宿主只读快照读取真实聊天历史
  （即使 bot 当前没在运行也读，不再像旧版「bot 没跑就给空历史」）；没给或空串按纯人设上下文试算。
- `sender`（可选字符串）、`is_group`（可选布尔）：模拟发言人（wxid 或昵称）与是否按群聊组装。
- `include_images`（可选布尔，默认 `false`）：沙盒试算时是否真实读取本地图片像素附带测模型。仅当 `mode="reply"` 且线上配置 `[multimodal].enable=true` 时生效——从 `target` 的只读历史里取最近最多 `max_images_per_turn` 张图片，在内存解密编码后附在发给模型的最后一条 `user` 消息上（绝不向微信发消息，也不改线上状态）。`mode="context_only"`、多模态未开启或命中本地规则未调模型时一律不读像素。
- `mode`（可选字符串）：`"context_only"` 或 `"reply"`（省略默认 `"reply"` 保持旧行为）：
  - `"context_only"`：**只跑配置层门禁判定和上下文组装，不调用模型**——零 token 消耗、不计 LLM 配额、不改心情/记忆账本（只读快照视图）；
  - `"reply"`：调用当前配置的模型试算回复（走统一配额与熔断包装，**会计配额**）。不修改持久心情/记忆账本，不推进真实兜底轮换位置；
    若模型未成功或返回兜底，结果里的 `failure` 与 `source`（`"fallback"`）会如实说明，不再拿兜底话术冒充模型输出。

返回（字段始终全给，不适用的为 `null` 或空数组）：

```json
{
  "ok": true,
  "target": "wxid_friend",
  "is_group": false,
  "speaker": "小满",
  "reply": null,
  "source": null,
  "llm_ms": null,
  "context": { "tokens": 1980, "budget": 150000, "percent": 1, "history_total": 40, "history_full": 8, "history_compressed": 0, "history_folded": 0, "compressed": false },
  "system_preview": "…system 全文…",
  "note": null,
  "gate": { "would_trigger": true, "blocked_by": null, "reason": null },
  "llm_enabled": true,
  "llm_disabled_reason": null,
  "messages_preview": [ { "role": "system", "content": "…" }, { "role": "user", "content": "…【本轮新消息】…" } ],
  "images_attached": 0,
  "failure": null
}
```

`gate` 给配置层触发门禁判定（`would_trigger` / `blocked_by` 如 `"allow"`、`"reply_in_group"`、`"group_only_at"`、`"ignore_senders"` 等 / `reason`）；
运行时静音/冷却/接管状态看 `bot_status`。`messages_preview` 是实际组装出来会发给模型的文本消息预览（含 system 和历史/本轮块，**不含 base64 图片字节**）。
`images_attached` 是本次试算**实际附给模型的本地图片像素张数**（默认 `0`）；请求了 `include_images` 但最终为 `0` 时，`note` 会明确说明未附原因（图片未下载/密钥仍在后台探测/历史无图片/多模态未开等），此时模型并未看到任何图片画面。
`mode="context_only"` 时 `reply`/`source`/`llm_ms` 为 `null`。`bot_test` 不锁客户端全窗口（有自己的试算忙碌标志）。

### `bot_mute`（单会话静音 / 清除人工接管暂停）

参数：`{ "target": "wxid_x", "muted": true, "clear_takeover": false }`（`target` 必填非空；`muted` 可选布尔；`clear_takeover` 可选默认 false）。
静音与接管状态由常驻状态机维护，**不再要求 bot 处于 running 才允许设置，停启 bot 也不清空**。
返回：`{ "ok": true, "target": "wxid_x", "muted": true, "muted_targets": ["wxid_x"], "takeovers": [] }`。

### `bot_mood`（查看/维护实例化心情与记忆账本）

参数：`action`（可选，默认 `"get"`）、`target`、`nickname`、`mood`、`fact`、`index`（后几项按 action 需要提供）。
支持 `action`：`list` / `get` / `set_nickname` / `set_mood` / `add_fact`（`fact` 去空白后至少 4 个字符）/ `remove_fact` / `reset`。
`get` 纯只读不往账本插入默认用户。

- `action == "list"`（或 `get` 且 `target` 为空）返回 `{ "ok": true, "users": [ { "target", "mood", "tone", "nickname", "facts_count", "updated_at" } ] }`；
- 单条目 action 返回 `{ "ok": true, "target", "mood", "tone", "nickname", "intimacy", "last_reason", "updated_at", "dims": {...}, "facts": [...] }`（与实例化 `MoodStore` 的 `MoodEntryView` 一致）。

## config_get / config_set

`config_get` 参数：无。返回当前配置原文 + 解析/校验结果：

```json
{
  "ok": true,
  "path": "C:\\Users\\name\\bot-config.toml",
  "text": "...",
  "valid": true,
  "problems": [],
  "syntax_valid": true,
  "bot_valid": true,
  "bot_problems": [],
  "rev": "fnv1a内容哈希或等效版本串"
}
```

校验层次明确分开（保留旧字段语义兼容）：
- `valid` 与 `syntax_valid`：宿主语法/字段类型结构是否通过（`parse_host`）——所以空 `targets`/`allow` 等未填完的 bot 规则仍可保存，返回 `valid=true`；
- `bot_valid` 与 `bot_problems`：严格 bot 启动语义校验（`BotConfig::validate()`）是否通过。`bot_valid=false` 时配置仍可保存，但 `bot_set(running=true)` 会拒绝启动并给出原因，界面据此同时展示「格式正确，但 bot 还不能启动：…」；
- `rev`：当前文件内容的版本标识（内容哈希），供并发修改保护使用。

`config_set` 参数：

```json
{ "text": "targets = [...]", "save": true, "base_rev": "可选：config_get 读到的 rev" }
```

`save: false` = **只校验不保存**（GUI 边打字边校验用）。
engine 必须做**宿主配置校验**（TOML 语法、字段类型、`deny_unknown_fields` 未知字段、段落结构位置），**不通过就不落盘**。

**兼容保留的旧顶层段 `[recall_guard]`（2026-12-27 起不再驱动通道2）**：`bot-config.toml` 仍接受可选顶层表 `[recall_guard]`（属于合法宿主段，已进 `config_check` 白名单，段内未知键由 `RecallGuardConfig` 的 `deny_unknown_fields` 拒绝），以便旧文件在 `config_get` / `config_set` 中原样解析与保留注释。但自 2026-12-27 用户授权全量拦截与 profile 维护起，engine **不再读取 `[recall_guard]` 来驱动通道2 桥接**：通道2 的 `enabled`、`all_sessions`、`filter_session`、`dry_run`、`badge_enabled`、`badge_text`、`heartbeat_timeout_ms` 统一由 profile `[recall]` 段维护，通过下文 `profile_recall_get` / `profile_recall_set` 读写与**热重配**。旧的「真拦截强制 `filter_session` 非空、空过滤仅允许 `dry_run=true`」限制已随全量授权移除（全量模式 `all_sessions=true` 传空过滤给 detour，匹配所有会话）。

> **宿主配置校验 ≠ bot 启动校验（M21 起明确分开）**：整个软件的配置文件不该因为没有填机器人规则就打不开界面。因此空 `targets=[]`、空 `allow=[]`、暂无规则属于合法的“未启用 bot”配置，`valid`/`syntax_valid` 为 `true` 且可保存（`bot_valid` 另给 `false`）；它们被 engine 读到后白名单按空处理（拒发一切）、`auto_restore` 不启动 bot。真正调用 `bot_set(running=true)`、独立 `wxlink-bot` 或试算时仍执行严格 `BotConfig::validate()`（非空 `targets`、非空 `allow`、至少一种回复来源——启用中的 LLM 或规则/兜底等；启用 LLM 时允许不配 fallback 以在模型失败时保持沉默），不满足直接报错拒绝启动。默认值参见 `wxlink init` 生成的安全模板（含 `draft_mode=true, resident=false`）。

### 校验失败返回 ok:true，不是 ok:false

这是 2026-11-11 修正的。原来的形状是：

```json
{ "ok": false, "error": { "code": "bad_params", "message": "配置有问题：\n  1. ..." } }
```

问题在于「配置里有错」是一次**成功的校验**，结论是「不合法」，
不是协议层面的失败。用 `ok:false` 有两个实际后果：

1. GUI 的通用错误分支只能拿到一句 message，拿不到结构化的 `problems` 数组，
   没法逐条显示「第 2 条：字段类型不对」
2. MCP 客户端会把「用户配置写错了」当成工具调用失败，
   AI 会以为是自己参数不对而去重试

现在的形状（和 `config_get` 一致）：

```json
{
  "ok": true,
  "saved": false,
  "valid": false,
  "problems": [
    "配置解析失败: TOML parse error: invalid type: string \"a\", expected a sequence",
    "字段 `targets` 需要是字符串数组"
  ],
  "path": "C:\\Users\\name\\bot-config.toml"
}
```

`problems` **永不为空**：拆不出条目时会把整段错误文本作为唯一一条返回，
客户端不需要处理「失败但没原因」这种情况。

`save: true` 且校验通过时：

```json
{ "ok": true, "saved": true, "valid": true, "syntax_valid": true, "bot_valid": true, "rev": "新内容版本串", "changes": ["配置已生效"] }
```

`changes` 是热重载产生的变更描述，给 GUI 日志区用。写盘用**同目录临时文件 + 原子 rename**，备份后缀时间戳精确到毫秒避免同秒覆盖。

- **乐观并发保护（CAS）**：若请求带了非空 `base_rev`（通常取上次 `config_get` 的 `rev`）且当前磁盘文件的 `rev` 与之不一致，说明配置已被其它窗口/程序改过了——**不覆盖文件**，返回：

  ```json
  { "ok": true, "saved": false, "conflict": true, "current_rev": "当前最新rev", "rev": "当前最新rev" }
  ```

  GUI 收到 `conflict: true` 应提示用户「配置已被其它入口修改」，由用户选择重新加载最新文本或在此基础上重试（把新的 `base_rev` 一并提交）。`save:false` 纯校验不做版本冲突判断。不传 `base_rev` 时保持原有覆盖行为以兼容旧客户端。

- 保存成功后 engine **立即应用一次**配置（含 `resident` 常驻开关与 bot 订阅），并把内部文件监听器基线更新到刚写入的内容，**不会**在随后 500ms 的轮询里再重复热重载第二次。
- `resident`（宿主注入开关）独立应用：即使新保存的配置未通过 bot 严格 `validate()` 导致运行中的 bot 保持旧规则参数不动，`resident` 开关本身仍按新值生效；`changes` 里带中文说明指出 bot 规则参数保持原值的原因。bot 没在运行时，`bot` 订阅不会仅因配置里写了 `targets` 就被自动拉起监控（`targets` 非空不等于 bot 在跑）。

路径选择见[开发环境 · 首次初始化与目录选择](engineering/development.md#首次初始化与目录选择m21起)：默认 `Selection`（不传目录参数）为 Runtime 运行根，因此 GUI 默认拉起 engine 时传 `--data-dir <解析后的根>` 并在 `ping` 里带 `expected_root` 核对；只有显式 `--legacy-paths`（或客户端代码显式构造 `Selection::Legacy`）才走不带路径参数的 Legacy 握手。

## profile_recall_get

读取当前运行 `Weixin.dll`（文件大小 + SHA256 精确匹配 profile）对应的 profile TOML 原文、`[recall]` 通道2 策略与 `[ui_enhance]` 本体增强绘制策略（`injects=false`、`writes_wechat=false`、`is_long_running=false`，只读磁盘文件与桥接内存状态，不注入微信）。

参数：无（空对象）。

请求示例：

```json
{ "id": 101, "v": 1, "op": "profile_recall_get" }
```

返回 `data` 示例：

```json
{
  "ok": true,
  "saved": false,
  "path": "C:\\Users\\name\\profiles\\4.2.1.57.toml",
  "version": "4.2.1.57",
  "text": "[recall]\nenabled = false\nall_sessions = true\n",
  "rev": "profile文本SHA256版本串",
  "valid": true,
  "syntax_valid": true,
  "problems": [],
  "recall": { "enabled": false, "all_sessions": true, "filter_session": "", "dry_run": false, "badge_enabled": true, "badge_text": "已防撤回", "heartbeat_timeout_ms": 5000 },
  "ui_enhance": { "enabled": false, "show_seconds": true, "show_sender_wxid": true, "show_group_role": true, "show_sender_name": false, "placement": "beside_bubble" },
  "guard_status": { "running": false, "enabled": false, "installed": false },
  "ui_enhance_status": { "running": false, "enabled": false, "drawn_tags": 0 }
}
```

`recall` 为 profile `[recall]` 的 7 个运行策略字段；`ui_enhance` 为 profile `[ui_enhance]` 的 6 个绘制策略字段；`guard_status` 与 `ui_enhance_status` 为共用桥接的实时状态（通道2 状态字段同 `recalls` 章节的 `recall_guard`）。GUI 配置窗口「微信本体增强」分类内的两份表单共享同一份 `text` 与 `rev`。

## profile_recall_set

校验或保存 profile 的通道2 与本体增强绘制运行策略，并在 `save: true` 落盘后立即触发 engine 桥接**非阻塞热重配**（`injects=false`：本请求只做本地文件读写与非阻塞桥接调度，真正的拉泵/安装 E8/绘制同步/卸载自卸都在后台桥接线程完成；`writes_wechat=false`、`is_long_running=false`）。

参数：

```json
{ "id": 102, "v": 1, "op": "profile_recall_set", "text": "[recall]\nenabled = true\nall_sessions = true\nheartbeat_timeout_ms = 5000\n\n[ui_enhance]\nenabled = true\nshow_seconds = true\n", "save": true, "base_rev": "可选：profile_recall_get 读到的 rev" }
```

- **`save: false` = 只校验不保存**（GUI 边编辑边 400ms 防抖校验用），返回 `saved: false`、`valid` 与 `problems[]`，不做 `base_rev` 冲突判断。
- **可写键白名单（安全门禁）**：与当前磁盘 profile 文件比较，**只允许修改 `[recall]` 的 7 个策略键与 `[ui_enhance]` 的 6 个绘制策略键**（`[recall]`：`enabled`、`all_sessions`、`filter_session`、`dry_run`、`badge_enabled`、`badge_text`、`heartbeat_timeout_ms`；`[ui_enhance]`：`enabled`、`show_seconds`、`show_sender_wxid`、`show_group_role`、`show_sender_name`、`placement`）。其余一切值——包括 `call_site_rva` / `target_fn_rva` 等 RVA、所有结构体偏移、`expected_call_hex`、`ret_value`、`verified`、`[meta]`、`[qt]`、`ui_enhance` 内的任何额外未知键以及其它任何段——哪怕改了一个数也必须返回 `ok:true, saved:false, valid:false, problems:[...]`，绝不落盘。RVA/偏移等只能走离线适配验证流程改文件。
- **字段与全量规则**：`enabled=true` 要求 `verified=true`；`all_sessions=true`（默认全量拦截所有会话）时 `filter_session` 可空且被忽略；`all_sessions=false` 时 `filter_session` 必须非空。`heartbeat_timeout_ms` 必须为 `0`（禁用心跳超时自卸，仍保留 owner 看门狗自卸）或 `2000..=60000` 毫秒（默认 `5000`）；`badge_enabled=true` 时 `badge_text` 非空（≤64 字）。`[ui_enhance]` 的 `placement` 只能是 `"beside_bubble"`（气泡外侧并排，默认）或 `"below_bubble"`（气泡下方，空间不足自动回退外侧）；`[ui_enhance]` 段缺省且全默认时无需凭空建表。运行时执行增强绘制的 payload Qt 操作强制要求 profile `[qt].verified = true` 且非反射 `LoadLibrary` 模式。校验失败同样返回 **`ok:true` + `valid:false` + `problems[]`**，不是 `ok:false`。
- **乐观并发冲突（CAS）**：`save: true` 且携带非空 `base_rev` 与当前磁盘 `rev`（SHA256）不符时，不覆盖文件，返回 `{ "ok": true, "saved": false, "conflict": true, "current_rev": "...", "rev": "..." }`，客户端应保留未保存文本与 `dirty`。

校验成功返回 `data` 示例（`save: true` 已落盘时 `saved` 为 `true`）：

```json
{ "ok": true, "saved": true, "valid": true, "syntax_valid": true, "problems": [], "rev": "新profile文本SHA256版本串", "guard_status": { "running": true }, "ui_enhance_status": { "running": true } }
```

**保存后的热重配、共用标准泵、本体增强绘制与自动卸载语义**（由 profile 维护，绝不改写 `bot-config.toml` 的 `resident`/`inject_mode`）：

- 桥接为**通道2 与本体增强绘制共用的同一实例**（`[recall].enabled || ui_enhance.active()` 时拉起，二者全关时退出）：非阻塞换代，先给旧线程发停止标志，旧线程完成「清全部 Qt 标签（`wxlink_recall_badge_` 与 `wxlink_meta_tag_`）→ 还原并回读校验原 `E8` → 退出常驻泵并 `FreeLibrary` 自卸 DLL」后退出，engine 确认 `is_finished()` 后才起新一代，两代绝不重叠，也绝不互相杀泵。
- 桥接自动拉起（或复用本 engine 托管的健康）标准 `LoadLibrary` 托管常驻泵（`owner_pid` 绑定 engine PID）。进程级 `inject_mode` 只在内存临时设为 `LoadLibrary`，自卸后恢复原值，不落 `bot-config.toml`。仅开启本体增强绘制（通道2 `enabled=false`）时不安装 `E8`，但仍照常每约 0.3s `drain` 续心跳。
- **本体增强绘制数据链路与防错配**：payload 的 `QtQueryChatRows`（内部 payload op，只读不碰 SQLite）返回可见 `MessageView` 消息行摘要（行地址、局部几何、可见 `ChatBubbleFrame` 位置尺寸、可见正文 `XTextView` 文本、时间分隔条文本、防撤回角标位置）与左栏会话单元文本摘要；宿主用零注入只读快照 `Service::read_messages`（只读解密快照，绝不查 `SessionTable`）与 `chat_room.owner` + `ext_buffer` 顶层 field 5 群管理员列表做单调子序列对齐（时间分隔条作为锚点可与同分钟下一条消息共享 DB 下标），再经 `QtSyncEnhance` 在 GUI 线程创建/原地更新/删除纯 `QLabel`（`wxlink_meta_tag_` 前缀，不含任何 payload 函数指针，应用前复核目标行父指针与 y 坐标漂移防贴错复用行）。无文本的非文本气泡只有在被前后两个强锚点无间隙连续夹住（DB 消息跨度恰好等于中间非分隔条可见行数）时才绘制，纯图片无可信锚点或会话未确认时主动清空标签、绝不猜测画错。身份标签区分 `群主`（`chat_room.owner`）与 `群管理`（`ext_buffer` field 5 管理员列表），与防撤回角标位置冲突时自动避让。
- **心跳自卸与持续值守语义（与注入保活同理）**：桥接是否继续由**宿主桥接心跳**决定，而不是由有没有撤回事件发生决定。payload 在 `RecallGuardDrain` 收到轮询（worker 每约 300ms 一次）时刷新单调时钟心跳时间戳、武装桥接心跳并同步 profile 最新 `heartbeat_timeout_ms`。**只要桥接活着心跳不断，哪怕一直无人撤回也一直持续值守（拦截与/或绘制），绝不脱防、绝不因空闲自卸**（代码里没有任何按无撤回事件/空闲时长自退的分支）。自卸触发分两类：①**心跳超时自卸兜底**——`heartbeat_timeout_ms > 0` 且（E8 仍 `installed` 或桥接心跳已武装，含仅开增强绘制的场景）而超过该毫秒数未收到 `drain` 心跳时（典型为桥接卡死/宿主假死；engine 进程退出/崩溃则由 owner 进程句柄看门狗 ≤250ms 触发），payload 常驻泵在自己的循环里检测到后**主动清全部 Qt 标签、还原校验 `E8`、先撤常驻标志并走 `prepare_dll_unload` 闸门 + `FreeLibrary` 自卸 DLL**；此外泵循环无论因何种原因退出都会在自卸前统一清理全部本工具 Qt 标签。宿主 worker 发现常驻标志/owner/模块消失会立即退出并进入停放，绝不发起循环重注或反复单次注入。②**立即主动卸载**——手动关闭（通道2 关 `enabled=false` 且增强也未开启）、热重配换代停旧或引擎正常停机（`shutdown_now`）时，worker 不等心跳超时立即执行清标签+还原 E8+退泵自卸 DLL。自卸收尾后状态带 `dll_unloaded: true, modules_left: 0`（手动/停机路径 `auto_unloaded: false` 且 `unload_reason: "bridge_stop"`；心跳超时自卸后由 worker 确认记 `auto_unloaded: true, unload_reason: "heartbeat_timeout"`）。自卸后保持停放，**不自动循环重注**；显式 `profile_recall_set {save:true}` 保存、修改策略键或重开开关才重新武装/换代。直接手改磁盘 profile TOML 保存同样由 engine 每秒一次的 mtime 检查自动热重配（语法或策略校验失败时继续沿用上一份好配置并在 `guard_status.profile_load_error` 报错）。

## watch_set / watch_status

`watch_set` 参数：

```json
{ "targets": ["wxid_xxx"], "running": true }
```

可选参数 `subscriber`（字符串）：订阅方标识。底层监视线程只有一套，但逻辑上按订阅方隔离：

- 省略或传空串：操作名为 `"legacy"` 的传统订阅（兼容旧 `watch_set` / `wxlink-ctl` 调用），
  **只改 legacy 订阅，绝不再改动或停掉 bot 自己的订阅**；
- 非空 `subscriber`（如 MCP 推送传 `"mcp:<实例id>"`）：只更新该名字的订阅；`running=false` 只撤掉
  这一个订阅，**不会停掉其它订阅或 bot 的输入源**。非 `"legacy"` 的具名订阅绑定发起请求的客户端连接，
  该客户端断开时 engine 自动清理其名下订阅（避免 MCP 崩溃残留永远摘不掉的监控目标）；
- `"bot"` 是内部自动回复保留的订阅名，外部 `watch_set` 传 `"bot"` 会被拒绝（返回错误码 `bad_params`），防止覆盖 bot 输入源；
- 底层监控实际目标集合 = 所有订阅 `targets` 的**并集**（去重）。并集未变化时不重启监视线程；
  并集变化做增量调整时，**保留仍在监控表的 `local_id` 游标**（不为保留表重新取 `MAX` 建基线），
  重启空窗内到达的未读消息继续补扫交付。

`watch_status` 返回：

```json
{
  "ok": true,
  "running": true,
  "targets": ["wxid_xxx"],
  "seen": 40,
  "subscriptions": [
    { "id": "legacy", "targets": ["wxid_xxx"] }
  ]
}
```

`targets` 为当前所有订阅的并集，`subscriptions` 按 `id` 排序列出每个订阅的目标，`running` 仍表示
底层监视线程真实存活且并集非空。

### `running` 的语义：**真的在跑**，不是「用户想让它跑」

`running` 是「监视线程此刻活着」的实测值。线程因连续扫描失败退出、
或任何原因没了之后，这里立刻变 `false` —— 即使配置里
`targets` 还在、用户也没点过停止。

```text
running = false + targets 非空   -> 线程死了，engine 正在自动重建
running = false + targets 空     -> 用户就没配，本来不该跑
running = true                   -> 真的在盯
```

**为什么这个区分重要**：监控是 bot 唯一的消息来源。
之前 `running` 只是个「意图」布尔值，线程死了没人改它，
于是引擎空跑 7 小时、界面全绿、一条消息都不回（2026-11-12）。
客户端**不要**自己拿 `targets` 非空去推断「在跑」，一律信 `running`。

engine 侧还有自动重建：线程意外退出后按 1s/2s/4s… 退避重试，
连续 6 次失败就放弃并在日志里明确告警（引擎主循环已在跑，
不会无限注入把微信拖死）。

## recalls

实时撤回留档查询（只读，不触发注入：`injects=false`、`writes_wechat=false`、`is_long_running=false`）。
`mode` 可选 `"archive"`（默认，路径 A 只读实时留档 + 滑窗差集 + 已合并的外部拦截留档记录）或 `"external"`
（路径 B / 通道2 外部源列表；未注册外部源时返回业务错误 `external_not_configured`）。

`items[]` 元素字段固定如下（`source` 取值：`tip` 精确提示命中、`diff` 滑窗差集、`external` 通道2 主动拦截已保原文、`dry_run` 拦截模块只记录探针事件）：
`server_id`、`tip_local_id`、`tip_text`、`session`、`sender`、`sender_wxid`、`orig_kind`、`orig_text`、
`orig_local_id`、`orig_db`、`orig_created_at`（整数秒）、`recalled_at`（整数秒）、`source`、`orig_media_path`。
`tip_local_id` 非空时客户端可将其精确挂到对应 `10002` 撤回提示气泡下；为空表示该记录暂无对应提示气泡（如主动拦截后未产生提示行）。
`ui_enhance` 为本体增强绘制桥接实时状态快照对象（字段含 `running`、`enabled`、`phase`（`ok`/`no_visible_chat`/`session_unresolved`/`query_error`/`sync_error` 等）、`drawn_tags`，识别到会话时带 `session`/`is_group`/`visible_rows`/`matched_rows`/`owner`/`admin_count`）；`recall_guard` 为通道2 后台桥接运行状态快照对象（必有布尔字段 `running`、`enabled`、`installed`，未开启时为 `{"running":false,"enabled":false,"installed":false}`；运行中另带 `all_sessions`（全量模式标记）、`filter_session`（单会话过滤时的有效过滤串）、`dry_run`、`badges_enabled`、`heartbeat_timeout_ms`（心跳超时自卸阈值，0 表示禁用）与 `active_secs_now`（本次已持续值守秒数，无人撤回也一直增长）；自卸收尾后带 `dll_unloaded`、`modules_left`、`badges_cleared`：手动关闭/换代/停机路径带 `auto_unloaded: false, unload_reason: "bridge_stop"`，心跳超时自卸后由 worker 确认记 `auto_unloaded: true, unload_reason: "heartbeat_timeout"`；异常或保护驻留时可能带 `error`/`last_error`/`profile_load_error`/`unsafe_unload_refused`）。

`recalls` 参数示例：

```json
{ "id": 91, "v": 1, "op": "recalls", "mode": "archive", "session": null, "limit": 50 }
```

`recalls` 返回示例（`mode="external"` 时结构相同，`mode` 字段为 `"external"`）：

```json
{
  "ok": true,
  "mode": "archive",
  "external_available": true,
  "recall_guard": { "running": true, "enabled": true, "installed": true, "all_sessions": true, "filter_session": "", "dry_run": false, "badges_enabled": true, "heartbeat_timeout_ms": 5000, "active_secs_now": 8 },
  "ui_enhance": { "running": false, "enabled": false, "drawn_tags": 0 },
  "count": 1,
  "items": [
    {
      "server_id": "100000000000000001",
      "tip_local_id": "",
      "tip_text": "示例会话撤回消息（主动拦截通道）",
      "session": "wxid_example",
      "sender": "示例好友",
      "sender_wxid": "wxid_sender_example",
      "orig_kind": "text",
      "orig_text": "被保留的原消息正文",
      "orig_local_id": "1024",
      "orig_db": "message_0.db",
      "orig_created_at": 1700000000,
      "recalled_at": 1700000010,
      "source": "external",
      "orig_media_path": ""
    }
  ]
}
```

## contacts

实时只读通讯录/好友分类列表。协议 v1 追加 op，`injects=false`、`writes_wechat=false`、`is_long_running=true`。固定走 engine 的 `readonly_snapshot` **零注入**快照后端（内部固定使用 `snapshot_read` 后端：即使用户把 `read_mode` 切到实验性 `resident_payload`，本 op 也不加载 payload、不注入），复用 engine 明文快照缓存与 WAL 增量回放，不要求事先跑 `dbbackup`。后台在交互只读 worker 池（`read_pool`）执行，队列满返回 `server_busy`（带 `retry_after_ms`）。

参数（均可选，但显式给出时必须类型与范围合法，否则返回 `bad_params`，不做静默截断）：
- `kind`（字符串，默认 `"friend"`，不区分大小写）：`friend`（个人好友：`local_type=1`、`flag` 含 bit 1、`delete_flag=0`，且非群、非 `gh_` 公众号、非 `@openim`）、`group`（群聊）、`official`（`gh_` 公众号）、`openim`（`@openim` 企业微信联系人）、`stranger`（`stranger` 表陌生人，`source_table="stranger"`）、`cached`（`contact` 表 `local_type=3` 的非好友群成员缓存，**不是好友**）、`other`（其余未分类 `contact` 行）、`all`（`contact` 全部 + `stranger` 按 username 去重合并，`contact` 优先）。
- `query`（字符串，默认 `""`）：在 `display_name`/`nick_name`/`remark`/`alias`/`username` 中做不区分大小写子串匹配。
- `limit`（整数，默认 50，显式给出须 `1..=500`，`0` 报 `bad_params`）；`offset`（整数，默认 0，`>=0`）。
- 排序：`display_name.to_lowercase()` 升序，再按 `username` 升序。`total` 为过滤后的全量匹配数（不受分页影响）。

请求示例：

```json
{ "id": 101, "v": 1, "op": "contacts", "kind": "friend", "query": "张", "limit": 50, "offset": 0 }
```

返回示例（`data` 对象；`owner` 仅群非空，`member_count` 仅群且在 `chatroom_member` 可用时有值，`source_table` 标明 `id` 属于 `contact` 还是 `stranger` 命名空间）：

```json
{
  "ok": true,
  "read_only": true,
  "source": "readonly_snapshot",
  "kind": "friend",
  "query": "",
  "total": 1,
  "returned": 1,
  "limit": 50,
  "offset": 0,
  "has_more": false,
  "contacts": [
    {
      "id": 12,
      "username": "wxid_demo_friend",
      "alias": "demo_alias",
      "nick_name": "Demo Nick",
      "remark": "示例备注",
      "display_name": "示例备注",
      "local_type": 1,
      "flag": 3,
      "verify_flag": 0,
      "delete_flag": 0,
      "category": "friend",
      "is_friend": true,
      "is_group": false,
      "in_chatroom": false,
      "owner": "",
      "member_count": null,
      "source_table": "contact"
    }
  ]
}
```

## moments

实时只读朋友圈时间线（`sns.db` 的 `SnsTimeLine`）。协议 v1 追加 op，`injects=false`、`writes_wechat=false`、`is_long_running=true`，固定零注入 `readonly_snapshot` 快照，后台交互只读 worker 执行。只读当前快照，不联网刷新朋友圈、不下载媒体；返回模型不含 CDN `token`/`key`/`enc_key` 或原始 XML。`sns.db` 的 `tid` 在真实库中是有符号负数 `i64`，`createTime` 在 XML 内（秒级）。

参数：
- `query`（字符串，默认 `""`）：匹配正文 `text`、`share_title`、`share_desc`、`share_url`、`nickname`、`user_name` 的不区分大小写子串。
- `user`（字符串，可选）：按作者 `user_name` 或昵称精确匹配（空串视为未传）。
- `after_time` / `before_time`（整数 Unix 秒或非空日期字符串 `YYYY-MM-DD` / `YYYY-MM-DD HH:MM:SS`，两端包含）：`after_time` 下界与 `days` 计算出的下界取较大者。
- `days`（整数 `>=1`，可选）：最近 N 天，由 engine 在请求执行时刻计算下界。
- `limit`（整数，默认 20，显式给出须 `1..=200`）、`offset`（整数，默认 0，`>=0`）；`after_time > before_time` 报 `bad_params`。
- 排序：`create_time DESC, tid DESC`。XML 截断、标签闭合错配、根后多余内容或缺 `TimelineObject`/`createTime` 非法的行跳过并计入 `skipped_malformed`（`skipped_malformed` 为本次扫描全表的损坏行数）。

请求示例：

```json
{ "id": 102, "v": 1, "op": "moments", "days": 30, "limit": 20, "offset": 0 }
```

返回示例（`data` 对象；`share_*` 字段针对链接/视频号等分享卡片，`share_url` 保留 `__biz`/`mid`/`idx` 等文章定位参数但去除 `chksm`/`token` 等密钥参数与 fragment）：

```json
{
  "ok": true,
  "read_only": true,
  "source": "readonly_snapshot",
  "query": "",
  "total": 1,
  "returned": 1,
  "limit": 20,
  "offset": 0,
  "has_more": false,
  "skipped_malformed": 0,
  "posts": [
    {
      "tid": -3927136186580258019,
      "id": "1450923456789012345",
      "user_name": "wxid_demo_author",
      "nickname": "示例作者",
      "text": "示例正文",
      "create_time": 1798000000,
      "time_text": "2026-12-23 00:00:00",
      "media": [
        {
          "id": "m1",
          "kind": "image",
          "url": "https://example.qpic.cn/1",
          "thumb_url": "https://example.qpic.cn/2",
          "md5": "0123456789abcdef",
          "title": ""
        }
      ],
      "location": { "latitude": "31.23", "longitude": "121.47", "name": "示例地点", "address": "示例路1号" },
      "content_type": 1,
      "share_title": "",
      "share_desc": "",
      "share_url": "",
      "is_top": false,
      "private": false
    }
  ]
}
```

## favorites

实时只读收藏夹（`favorite.db` 的 `fav_db_item`）。协议 v1 追加 op，`injects=false`、`writes_wechat=false`、`is_long_running=true`，固定零注入 `readonly_snapshot` 快照，后台交互只读 worker 执行。URL 已剥离签名/密钥参数与 fragment；`cdn_datakey`/`cdn_thumbkey`/原始 XML 不返回；损坏或截断 XML 标 `parse_error=true` 且不填半截标题或原文；BOM 或异常前缀的疑似 XML 也不会把原始 XML 落入纯文本回退。

参数：
- `query`（字符串，默认 `""`）、`type`（字符串类型名或整数编号，可选；空字符串视为未传；未知类型名报 `bad_params`）、`tag`（字符串，标签子串，可选）。
- `after_time` / `before_time` / `days`：规则同 `moments`，作用在列 `update_time` 上（Unix 秒，两端包含）。
- `limit`（整数，默认 20，显式给出须 `1..=500`）、`offset`（整数，默认 0，`>=0`）。
- 排序：`update_time DESC, local_id DESC`。
- 跨库显示名：优先一次快照钉住 `favorite.db` 与 `contact.db` 把 `fromusr`/`realchatname` 映射为显示名（`contacts_available=true`）；若 `contact.db` 快照准备失败（如该库尚无可用密钥）而 `favorite.db` 可读，则自动降级只读 `favorite.db`，返回 `contacts_available=false` 且 `from_name`/`chat_name` 退回 wxid。缺 `fav_db_item` 必需列（`local_id`/`type`/`update_time`/`content`）返回 `schema_invalid`。

请求示例：

```json
{ "id": 103, "v": 1, "op": "favorites", "type": "file", "limit": 20, "offset": 0 }
```

返回示例（`data` 对象）：

```json
{
  "ok": true,
  "read_only": true,
  "source": "readonly_snapshot",
  "query": "",
  "total": 1,
  "returned": 1,
  "limit": 20,
  "offset": 0,
  "has_more": false,
  "contacts_available": true,
  "favorites": [
    {
      "local_id": 7,
      "server_id": 1001,
      "item_type": 8,
      "type_name": "file",
      "title": "示例文件.pdf",
      "description": "",
      "text": "示例文件.pdf",
      "url": "",
      "tags": ["work"],
      "source": "示例来源",
      "from_user": "wxid_demo_sender",
      "from_name": "示例发送人",
      "chat": "",
      "chat_name": "",
      "update_time": 1798000100,
      "update_time_text": "2026-12-23 00:01:40",
      "starred": false,
      "data_format": "pdf",
      "file_size": 1024,
      "duration": null,
      "full_md5": "d41d8cd98f00b204e9800998ecf8427e",
      "msg_id": "",
      "location": null,
      "items": [],
      "parse_error": false
    }
  ]
}
```

## group_members

实时只读指定群的成员列表。协议 v1 追加 op，`injects=false`、`writes_wechat=false`、`is_long_running=true`，固定零注入 `readonly_snapshot` 快照，后台交互只读 worker 执行。只反映本地快照内容，不触发在线刷新微信群成员。

参数：
- `group`（必填字符串）：群 wxid（如 `xxx@chatroom`）或**唯一精确匹配**的群名/备注（`contact.nick_name`/`contact.remark`）。精确匹配到多个不同群返回 `bad_params`（提示改用群 wxid）；找不到返回 `group_not_found`。返回中的 `group` 始终是解析出的真实群 wxid。
- `limit`（整数，默认 100，显式给出须 `1..=1000`）、`offset`（整数，默认 0，`>=0`）。
- 成员 wxid 只通过 `chatroom_member.member_id = contact.id` 关联（**不使用** `name2id.rowid` 猜测映射）。`group_nick` 来自 `chat_room.ext_buffer`，`display_name` 优先级为 `备注 > 群昵称 > 昵称 > alias > wxid > member_id`。`username` 无法解析的成员保留 `member_id`、计入 `unresolved_count`，绝不贴错别人的 wxid。

请求示例：

```json
{ "id": 104, "v": 1, "op": "group_members", "group": "room_demo@chatroom", "limit": 100, "offset": 0 }
```

返回示例（`data` 对象）：

```json
{
  "ok": true,
  "read_only": true,
  "source": "readonly_snapshot",
  "group": "room_demo@chatroom",
  "owner": "wxid_demo_owner",
  "total": 1,
  "unresolved_count": 0,
  "returned": 1,
  "limit": 100,
  "offset": 0,
  "has_more": false,
  "members": [
    {
      "member_id": 12,
      "username": "wxid_demo_owner",
      "nick_name": "Owner Nick",
      "remark": "群主备注",
      "alias": "owner_alias",
      "group_nick": "群内昵称",
      "display_name": "群主备注",
      "is_owner": true
    }
  ]
}
```

以上四个 op 与 `contacts` / `moments` / `favorites` / `group_members` 一一对应 MCP 实时工具 `wx_contacts` / `wx_moments` / `wx_favorites` / `wx_group_members`。GUI 的「数据浏览」页在「实时快照」数据源下也经命名管道复用这 4 个 op（类型化 `Cmd::Browse` 构造平铺参数，结果按同一组字段反序列化）；在「离线仓库」或纯离线模式下 GUI 直接后台线程调用 `wxlink-vault` 读本地备份，不经过 engine 协议。离线备份仓库里的同名数据请用 `wx_vault_*` 工具（不经 engine）；engine 未运行时实时 op 由 MCP 返回 `engine_unavailable`，连接错误码见上方错误码表。

## tables / backup

同 MCP 的 `wx_tables` / `wx_backup`，参数名保持一致：

```json
{ "db": "message_0.db" }
{ "target": "小满", "out_path": "C:\\out.db" }
```

## export_start / export_status / export_cancel

非阻塞后台多格式 / 批量 / 离线聊天记录导出，通过 `export` 事件持续广播进度：

- `export_start`：接收 `out_path`、`targets`（或 `target`）、`format`（`html`/`markdown`/`json`/`csv`/`sqlite`）、`include_media`、`incremental`、`overwrite`、`after_time`、`before_time`、`senders`、`kinds`、`img_key`、`xwechat_dir`、`from_db`，立即返回 `{ "ok": true, "running": true, "job_id": N }`。
- `export_status`：返回 `{ "running", "job_id", "stage", "target", "target_index", "target_total", "rows_done", "rows_total", "message", "canceled", "last_report", "last_error" }`。
- `export_cancel`：设置取消信号并立即返回 `{ "ok": true, "canceling": true|false }`。

---

## access_policy_get

读取访问控制策略文件（`access-policy.toml`）、4 类调用主体各自生效的 8 项能力布尔值，以及最近 30 条访问审计。协议 v1 追加 op，`injects=false`、`writes_wechat=false`、`is_long_running=false`，只读几 KB 本地文件，不执行 SQL、不注入、不联网。本 op **不受访问控制拦截**（对应能力映射为 `None`），即使某主体 `manage_config=false` 也能打开「配置 → 访问控制」页排查。

策略文件默认与 `bot-config.toml` 同目录（`access-policy.toml`），环境变量 `WXLINK_ACCESS_POLICY` 非空时优先使用该路径；审计文件默认在策略位于 `config/` 目录时写到同级 `../data/access-audit.jsonl`，否则与策略同目录的 `access-audit.jsonl`，环境变量 `WXLINK_ACCESS_AUDIT` 可覆盖。判定逻辑、8 项能力与默认规则见 `docs/ACCESS-CONTROL.md`。

请求参数：无（也可带通用来源标记 `client_origin`，取值 `cli` / `mcp` / `gui` / `other`，缺省按 `other`）。

请求示例：

```json
{ "id": 120, "v": 1, "op": "access_policy_get", "client_origin": "gui" }
```

返回示例（`data` 对象；`effective` 中 `change_policy` 对 `cli`/`gui` 默认 `true`、对 `mcp`/`other` 默认 `false`，其余能力默认 `true`；`broken_error` 非 `null` 表示文件存在但解析失败、当前处于安全模式，`enabled`/`effective` 为默认模板值，原文件文本仍在 `text` 中供查看修复）：

```json
{
  "ok": true,
  "path": "C:/Users/demo/AppData/Roaming/wxlink/config/access-policy.toml",
  "exists": true,
  "text": "enabled = true\naudit_enabled = true\n\n[mcp]\nchange_policy = false\n",
  "rev": "9b7d0c2f6a1e4d8f0c3b5a7981e2f4d6c8b0a2e4f6c8d0b2a4e6f8c0d2b4a6f8c0d2",
  "enabled": true,
  "audit_enabled": true,
  "broken_error": null,
  "effective": {
    "cli": {
      "read_chat": true,
      "read_contacts": true,
      "export_data": true,
      "send_message": true,
      "manage_config": true,
      "change_policy": true,
      "inject_ops": true,
      "process_control": true
    },
    "mcp": {
      "read_chat": true,
      "read_contacts": true,
      "export_data": true,
      "send_message": true,
      "manage_config": true,
      "change_policy": false,
      "inject_ops": true,
      "process_control": true
    },
    "gui": {
      "read_chat": true,
      "read_contacts": true,
      "export_data": true,
      "send_message": true,
      "manage_config": true,
      "change_policy": true,
      "inject_ops": true,
      "process_control": true
    },
    "other": {
      "read_chat": true,
      "read_contacts": true,
      "export_data": true,
      "send_message": true,
      "manage_config": true,
      "change_policy": false,
      "inject_ops": true,
      "process_control": true
    }
  },
  "recent": [
    {
      "ts": "2026-12-28 12:00:01",
      "principal": "mcp",
      "capability": "change_policy",
      "entry": "op:config_set",
      "target": "",
      "allowed": false,
      "code": "access_denied"
    }
  ]
}
```

审计条目字段固定为 `ts`（本地时间 `YYYY-MM-DD HH:MM:SS`）、`principal`（`cli`/`mcp`/`gui`/`other`）、`capability`（8 项能力 snake_case 名）、`entry`（入口标识，如 `op:config_set` 或 MCP 工具名）、`target`（仅目标 wxid 等短标识，最长 128 字符，绝不写消息正文/搜索词/SQL/配置全文）、`allowed`（布尔）与 `code`（`ok` / `access_denied` / `access_policy_broken`）。审计只记摘要、不记正文，超 8 MiB 滚动一次到 `.jsonl.1`。

engine 的访问门禁在 `dispatch_from`（主线程写路径）和 `dispatch_read_only`（只读 worker 池路径）解析出 `Op` 后统一执行：优先读 `WXLINK_ACCESS_POLICY` 或 engine 当前 `bot-config.toml` 同目录的 `access-policy.toml`，每次请求重新读取以支持热生效（文件不存在或 `enabled=false` 时全部放行）。主体取自请求参数 `client_origin`（未带则 `other`；CLI/MCP/GUI 客户端会分别自动带 `cli`/`mcp`/`gui`）。纯存活/状态轮询 op（`ping`、`status`、`bot_status`、`watch_status`、`export_status`、`engine_refresh`、`profile_recall_get`、`access_policy_get`）不拦截也不记审计；`send` 带 `dry_run: true` 时豁免访问门禁（仍走 engine 原有白名单预检）。`config_set` 先查 `manage_config`，`save: true` 且包含放宽变更（`allow` 新增 `"*"` 或新增目标、`[mcp].enable_uia_write` false→true、`draft_mode` true→false、`resident` false→true）时再查 `change_policy`，收窄 `allow` 不算放宽。策略未启用且请求放行时不写审计；被拒绝的请求（`audit_enabled=true` 时）与启用策略后非纯轮询请求的放行都会写审计。

## access_policy_set

校验或保存访问控制策略 TOML 全文到 `access-policy.toml`。协议 v1 追加 op，`injects=false`、`writes_wechat=false`、`is_long_running=false`。服务端在写盘前强制检查调用主体的 `change_policy` 能力（`evaluate_loaded`，不走 `manage_config`）：`change_policy` 被拒返回 `access_denied`。策略文件损坏时按安全模式拒绝 `Mcp`/`Other` 的改策略请求（返回 `access_policy_broken`），但放行 `Cli`/`Gui` 保存合法新策略以修复坏文件（避免损坏后连修复入口也锁死的死锁）。因此 MCP/其它管道客户端默认**不能**通过本 op 修改访问策略（默认 `mcp.change_policy=false`），而 CLI 与 GUI 默认可以。

请求参数（平铺在信封上）：
- `text`（必填字符串）：完整策略 TOML 文本，须符合 `AccessPolicy` 结构（`deny_unknown_fields`，子表 `cli`/`mcp`/`gui`/`other` 各含 8 个可选布尔键 `read_chat`/`read_contacts`/`export_data`/`send_message`/`manage_config`/`change_policy`/`inject_ops`/`process_control`）。拼错键名或类型错误直接判 `valid=false`，不会落盘。
- `base_rev`（可选字符串）：乐观锁版本号，填上次 `access_policy_get` 或保存返回的 `rev`。非空且与当前磁盘文件 `rev`（文件不存在时视为 `""`）不一致时，返回 `conflict=true, saved=false` 且不写文件、不覆盖 `.bak`。
- `save`（布尔，默认 `true`）：`save: false` 时只做 TOML 语法/字段校验与 `change_policy` 权限检查，不写盘、不查 `base_rev` 冲突、不生成备份；`save: true` 时才保存。

保存语义：父目录不存在时自动按私有 ACL 创建；首次创建直接写；覆盖已存在文件前先把旧内容写到同目录 `access-policy.toml.bak`（私有权限）；正文先写同目录隐藏临时文件并收紧 DACL，再原子 rename 替换；写入内容与磁盘原文逐字节相同时返回 `saved=true, unchanged=true` 且不刷新 mtime；成功后立即热生效，无需重启 engine。IO 失败返回错误码 `internal` 并在 `message` 给出原因。

请求示例（`save: true` 实际保存；若只校验把 `save` 改为 `false` 即可，`base_rev` 可留空字符串表示不校验版本）：

```json
{ "id": 121, "v": 1, "op": "access_policy_set", "client_origin": "gui", "text": "enabled = true\naudit_enabled = true\n\n[mcp]\nchange_policy = false\n", "base_rev": "", "save": true }
```

返回示例（`data` 对象，字段即 `SavePolicyResult`；`save: false` 校验通过时返回 `saved=false, valid=true, conflict=false` 与当前磁盘 `rev`）：

```json
{
  "ok": true,
  "saved": true,
  "valid": true,
  "conflict": false,
  "unchanged": false,
  "problems": [],
  "rev": "2c6f1a9d4e8b0c3d5f7a9b1c3d5e7f9a1b3c5d7e9f1a3b5c7d9e1f3a5b7c9d0e1",
  "path": "C:/Users/demo/AppData/Roaming/wxlink/config/access-policy.toml"
}
```

并发冲突或校验失败时仍返回 `ok: true`（信封请求本身成功），通过 `data.conflict=true`（附 `problems` 中文说明，GUI 应提示「重新加载」而非强覆盖）或 `data.valid=false`（`problems` 列出全部 TOML/字段错误）表达结果；只有参数缺失/类型不对（如无 `text`）或权限拒绝才返回 `ok: false`（`bad_params` / `access_denied` / `access_policy_broken`）。

## 事件

### message

监视线程收到新消息。

```json
{
  "db": "message_0.db",
  "table": "Msg_xxx",
  "local_id": "20245",
  "time": 1731200000,
  "type": 1,
  "kind": "text",
  "text": "今天有点累",
  "is_self": false,
  "sender_id": "55",
  "sender_wxid": "wxid_friend",
  "group_sender": null,
  "sender_name": "小满",
  "msg_key": "message_0.db|Msg_xxx|20245",
  "conversation_id": "wxid_friend",
  "is_group": false,
  "at_users": [],
  "quote_text": null
}
```

`msg_key` 是 `"{db}|{table}|{local_id}"` 三元组（分片 `local_id` 单独不唯一），
`conversation_id` 是路由层解析出的源会话 wxid/群 ID（未解析出时为 `null`），
`is_group` 为布尔值。

### decision

自动回复做出一次决策。**GUI 的消息区靠这个显示「为什么回/没回」**。

```json
{
  "table": "Msg_xxx",
  "text": "今天有点累",
  "action": "replied",
  "source": "llm",
  "llm_ms": 1962,
  "reply": "累就先歇会儿，别硬撑。",
  "target": "wxid_friend",
  "reason": null,
  "seq": 20246,
  "db": "message_0.db",
  "local_id": "20245",
  "msg_key": "message_0.db|Msg_xxx|20245"
}
```

`action` 取值：`replied` / `drafted` / `skipped` / `failed` / `dry_run`（另有 `rejected` 草稿拒绝事件）。
`drafted` 表示回复已写入待审批队列（字段带 `target` / `reply` / `source` / `llm_ms`，没有 `seq`）。
`target`、`reason`、`seq`、`db`、`local_id`、`msg_key` 键固定存在，不适用时给 `null`
（`seq` 仅 `replied` 可能有值；`reason` 在 `skipped`/`failed` 时必为非空字符串）。
supervisor 路径的 decision 还会携带可选键 `failure`（`{"kind": "...", "message": "..."}` 或 `null`）、`trigger_keys`、`draft_id`、`job_id`、`context`，旧客户端可忽略。

`source` 取值：`exact`（精确规则）/ `regex`（正则规则 `[regex]`）/ `contains`（包含规则）/ `command`（本地斜杠指令，如 `/help`、`/status`）/ `llm` / `fallback` / `none`。

`skipped` 的 `source` 固定为 `none`（只表示本轮没产出回复来源，不是原因本身），**跳过原因看 `reason`**；
`failed` 且 `source` 为 `none` 时同理（如发送被版本护栏拦截、投递失败）。
`reason` 典型值：「自己发的消息（防死循环）」「非文本消息（image）」「群聊未开启自动回复」「群聊仅回复 @我 / 点名 / 引用」
「主动插话概率未命中（…）」「主动插话冷却中（…）」「规则没命中，且没有兜底/LLM」或发送/模型失败原因。`msg_key` 优先于文本用于把决策挂到对应气泡上。

**模型调用失败但未配置兜底话术**时，状态机仍以 `action="skipped"`、`source="none"` 发出，
但 `failure` 非空且 `reason` 以「模型调用失败」开头、`message` 内嵌失败类别与脱敏后的网络/接口原因。
GUI 须把「`skipped` 且（`failure` 非空或 `reason` 以「模型调用失败」开头）」按失败展示（红色胶囊与 `error` 级日志），
普通 `skipped` 胶囊直接展示 `reason` 摘要而非「无来源」。

### status

顶层状态变化（微信起来/挂了、bot 启停）。`data` 形状同 `status` 的返回。

### log

```json
{ "level": "info", "ts": 1731200000, "text": "发送成功 seq=20246" }
```

### export

后台聊天记录导出任务的进度与终态推送，`data` 形状同 `export_status` 返回。

---

## 为什么事件要这么多字段

GUI 的消息区要显示「这条是被自动回复的还是我手动发的」。
如果 decision 事件只给一句「已回复」，GUI 就没法把
「自动回复 · LLM 1.9s」标在气泡上 —— 而这恰恰是
用户排查「为什么它回得这么怪」的关键信息。

宁可传输多几百字节，也不要让人去翻日志。
