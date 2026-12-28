# wxlink —— 项目约束

> 微信 4.x（当前 profile：4.1.15.56 / 4.2.0.52 / 4.2.1.52 / 4.2.1.57）Windows 注入项目，纯 Rust workspace。
> 这份文件是**动手前必须知道的**。详细原理看 `docs/`，不要在这里重复。

## 安全红线（永不违反，没有例外）

这个项目会在微信进程内执行代码。做错了的后果不是崩溃一个程序，
是**用户的微信崩掉、聊天记录损坏、或者以用户身份发出不该发的消息**。

| 红线 | 原因 |
|---|---|
| **零 hook** | 默认不改微信任何函数入口。只读内存 + 调用已有函数。**唯一受限例外见下表注（2026-12-26 用户书面授权）** |
| **SEH 包裹所有微信内部调用** | Rust 没有 `__try/except`，走 `wxlink_seh_run`。一次参数不对 = 访问违例 = 微信死。**注意 `int 0x29` fast-fail 与 `panic=abort` 不经过 SEH，必须从源头杜绝** |
| **`SessionTable` 及家族永久禁用** | 崩过两次，见 [INCIDENT](docs/incidents/2026-11-10-sql.md) |
| **watchdog 绝不调 `ExitProcess`** | 只报状态，不自杀 |
| **单次实验 ≤ 60 秒** | 超时说明参数不对，继续跑只会拖死微信 |
| **每次注入后检查微信 `Responding`** | 5 个 Weixin 进程必须全是 `True` |
| **payload DLL 只写自己的 IPC/日志文件** | 只允许写 `%TEMP%\wxlink-*`（响应、日志、句柄缓存、崩溃报告）与 `%TEMP%\wxlink-ipc\`。**不许读写用户文件、不许碰微信数据目录** |

**防撤回与 Qt UI 的受限授权边界（2026-12-26 用户授权）：**

- **拦截仅限 Call-site `E8` 单点改写**：默认 `零 hook` 不变。仅在用户显式开启防撤回拦截（profile `[recall].enabled = true`，默认 `false`；2026-12-27 前存于 `bot-config.toml` 的 `[recall_guard]` 仅兼容解析、不再驱动通道2）且 profile `[recall].verified = true`、`Weixin.dll` 大小+SHA256 精确匹配时，允许对 profile `[recall].call_site_rva` 指定的唯一一个下行 `revokemsg` 调用点（4.2.1.57 当前 `RVA 0x17aaf3a`；由 profile 单点指定，不允许同时改多点）的一条 5 字节 `E8` 调用指令**只改 4 字节 `rel32` 目标偏移**。**严禁改任何函数入口序言、严禁 vtable/IAT/INT3/硬件断点 hook、严禁碰上行 `/cgi-bin/micromsg-bin/revokemsg` CGI 或 AI 工具 `message::revoke_message`**。
- **卸载红线（防 UAF 高于一切）**：只要 Call-site `E8` 仍指向我们的代码，payload 模块就**绝不允许 `FreeLibrary` / 释放镜像**。泵退出或 DLL 卸载前必须先还原原 `rel32` 字节并确认在途调用退出；**还原失败时宁可把 `GUARD_ENABLED` 关掉做纯放行驻留、绝不卸载模块**。
- **会话范围（2026-12-27 用户授权全量拦截）**：通道2 支持**全量会话拦截**（profile `[recall].all_sessions = true` 为默认，开启即拦截所有会话的下行 `revokemsg` 并保留原行）；`all_sessions = false` 时仍按非空 `filter_session` 限定单个会话、其余会话原样放行（实验期单会话限制仅保留为可选调试模式）。拦截 detour 内只用 `ReadProcessMemory` 与无锁原子写环队列，禁止堆分配、禁止锁 guard、禁止阻塞 I/O。
- **通道2 参数由 profile 维护与心跳自卸（2026-12-27 用户授权并确认心跳方案）**：运行策略键（`enabled`、`all_sessions`、`filter_session`、`dry_run`、`badge_enabled`、`badge_text`、`heartbeat_timeout_ms`）统一在 profile `[recall]` 维护，引擎与桥接不得改写 `bot-config.toml` 的 `resident`/`inject_mode` 来适配通道2；运行时进程级 `inject_mode` 覆盖须仅驻内存并在卸载后恢复原值。开启通道2 由桥接拉起（或复用本 engine 托管的健康）标准 `LoadLibrary` 常驻泵（`owner_pid` 绑定 engine PID）。**自动卸载采用与注入保活同源的「心跳自卸」而非「空闲自卸」**：宿主桥接每次轮询 `RecallGuardDrain`（约 0.3s）即向 payload 续心跳，**只要心跳在续，哪怕一直无人撤回也必须持续拦截、绝不脱防**；**严禁按「无撤回事件/空闲时长」自卸或自退**（与 2026-12-24 常驻泵取消空闲自卸同源教训，初版 `auto_unload_idle_secs` 已废弃删除且不在可写白名单）。自卸触发仅限：①`heartbeat_timeout_ms > 0` 且 E8 仍 `installed` 而收不到 `drain` 心跳超过阈值（或 owner 进程句柄看门狗发现 engine 退出），由 payload 泵自己清全部 Qt 叠加标签（防撤回角标与本体增强标签）、还原校验原 `E8`、走 `prepare_dll_unload` 闸门确认在途归零后 `FreeLibrary` 自卸 DLL（心跳超时条件为 E8 仍 `installed` 或桥接心跳已武装，含仅开本体增强绘制场景）；②手动关闭使两者均不再活动、热重配换代停旧或引擎正常停机，由桥接 worker 立即执行同一套卸载不等超时。泵循环任何原因退出前都必须清干净本工具 Qt 标签，不留冻结标签。`heartbeat_timeout_ms` 默认 `5000`，允许 `0`（禁用心跳超时）或 `2000..=60000` 毫秒。自卸后宿主 worker 确认钩子消失进入停放、**不得自动循环重注或反复单次注入**，仅显式开启/保存配置、改策略键或重开开关再武装。RVA/偏移/`expected_call_hex`/`ret_value`/`verified`/`meta`/`[qt]` 禁止通过 `profile_recall_set` 改写，只能走离线适配流程（可写白名单仅为 `[recall]` 7 键 + `[ui_enhance]` 6 键）。
- **防 UAF 卸载底线不变**：只要原 `E8` 未能确认还原或仍有在途 detour 调用，payload 模块绝不 `FreeLibrary`（宁可纯放行驻留等待下次重试）；单实例常驻泵与 `INJECT_LOCK` 约束不变，自动化单元测试/带 `WXLINK_TEST_PIPE` 的测试引擎绝不触碰真实常驻开关文件。
- **微信本体增强绘制边界（2026-12-27 用户授权）**：本体增强标签（发送时间精确到秒 `HH:MM:SS`、发送者 wxid、群身份 `群主`/`群管理`、可选昵称，策略键 `enabled`/`show_seconds`/`show_sender_wxid`/`show_group_role`/`show_sender_name`/`placement` 在 profile `[ui_enhance]` 维护，默认 `enabled=false`）只允许在 GUI 线程创建/原地更新/删除**纯原生 `QLabel`**（`wxlink_meta_tag_` 前缀、虚表在 `Weixin.dll`、不存任何 payload 回调/函数指针、不连信号、不装事件 filter、不改虚表/窗口过程/notify），与防撤回角标互不混用 id 且位置避让。增强绘制与防撤回通道2 **共用一个 engine 桥接与标准 LoadLibrary 常驻泵**（`[recall].enabled || ui_enhance.active()` 拉起，全关/停机/心跳超时自卸），不得另起 worker 互相杀泵或争抢 `inject_mode`。payload 侧增强绘制只提供 `QtQueryChatRows`（只读行摘要，不写控件）与 `QtSyncEnhance`（贴/更新/删标签）两个非 SQLite 操作，**绝不通过 payload 读消息数据库或群表**；正文/时间/wxid 由宿主用零注入只读快照 `Service::read_messages` 单调子序列对齐计算，群主取 `chat_room.owner`、群管理员取 `chat_room.ext_buffer` 顶层 field 5。**防错配高于覆盖率**：无文本非文本气泡必须被两个强文本/时间锚点以连续等长跨度夹住才画，纯图片无锚点或会话未确认时必须清空标签，宁可少画绝不猜错。GUI 上防撤回通道设置与本体增强绘制统一归入 `WxLink 配置` 的「微信本体增强」分类（不再单独弹 `WxLink 防撤回通道` 窗口）。
- **Qt UI 扩展保持零 hook**：只允许调用已有 Qt 函数与 moc 属性接口（`invokeMethod` 闭包投递、`static_metacall`、`QWidget`/`QLabel` 构造与 `setParent`/`deleteLater`），禁止改虚表、`SetWindowLongPtrW`、Hook `notify`/绘制事件。Qt GUI 线程回调**必须标准 `LoadLibrary` 模式**（payload 检测 `reflective::is_reflective()` 为真时拒绝执行），回调内部独立 `wxlink_seh_run`，代码零 `unwrap`/`expect`/越界索引/堆分配（release `panic="abort"`，`catch_unwind` 不生效，SEH 也抓不住 `abort`）。
- **卸载清理失败宁可驻留**：Qt 侧自定义控件/引用清理失败或反射模式残留风险未排除时，禁止强卸 DLL。

### 崩溃留痕的边界（2026-11-12 加）

每个可执行文件启动时调 `wxlink_ipc::crash::install_panic_hook("名字")`，
panic 时把现场写到 `%TEMP%\wxlink-crash-<名字>-<pid>.txt`。

| 允许 | 禁止 |
|---|---|
| 在**宿主进程**（engine/gui/cli/mcp/bot/ctl）装 `set_hook` | **绝对不能**在 `wxlink-payload` 里装 —— 那是微信进程，全局 hook 会干扰微信 |
| payload 里用 `catch_unwind` + 读 payload，写到 `%TEMP%\wxlink-*` | payload 装 `set_hook`；读写用户文件或微信数据目录 |

**为什么这么严**：`set_hook` 是进程级全局状态。装进微信进程等于
改变了微信的 panic 行为 —— 一旦微信自己 panic，走的就是我们的 hook。
这违反零 hook 红线。

payload 那边只记 panic 消息（不记调用栈）到
`%TEMP%\wxlink-crash-payload-<微信pid>.txt`，
和它本来就写的响应文件、日志同一个目录，不越界。

**改任何碰微信内存的代码之前，先读 [docs/README.md](docs/README.md) 与 [docs/incidents/](docs/incidents/) 下的事故记录。**

## 架构不可动摇

**写入时一个进程注入，其余都是客户端；读取不注入。** 读消息、会话发现、监控和 MCP 查询走 `wxlink-core` 的只读快照后端（见 [实时只读链路](docs/READONLY.md)），不加载 payload。下面约束的是写入链路，不能把它删掉去让多个进程各自发送：

```text
wxlink-engine   ← 唯一注入方（INJECT_LOCK 串行）
wxlink-gui      ← 客户端，命名管道
wxlink-mcp      ← 客户端，命名管道
wxlink-cli      ← 客户端，直连 core（一次性命令）
wxlink-bot      ← 独立模式，直连 core
```

多个进程各自注入会导致**同一条消息被回复多次**。新增能力先问：
「这是走 engine 协议、core 只读快照，还是确实需要写 payload？」

**交互式访问控制约束**：CLI、MCP、engine 管道与 GUI 手动入口的权限判定统一走 `wxlink_paths::access`（策略存独立的 `access-policy.toml`，不放进 `bot-config.toml` 防 `wx_config_set` 直接覆写）。新增加外部入口必须调同一判定并带正确 `client_origin`（`cli`/`mcp`/`gui`），不得另起一套白名单逻辑；审计绝不写消息正文或搜索词。bot 内部自动回复治理链不套用交互式访问策略，继续走它自己的 `targets`/`allow`/`draft_mode`/限流。详见 [访问控制](docs/ACCESS-CONTROL.md)。

## 改动前必读（按改动对象选）

| 要动什么 | 先读 | 为什么 |
|---|---|---|
| 发送 / 发送者解析 | `SENDER.md` | 里面有**已被证伪**的旧结论，别用过时的表 |
| 监控 / 轮询 | [监控只改状态不启线程](docs/lessons/watch-state-not-thread.md) | 报成功但没做事，是最难查的一类 |
| 自动回复 / bot | `docs/BOT.md` + [bot 无消息来源](docs/lessons/bot-no-input-source.md) | 配置对 ≠ 能工作，还差一条数据通路 |
| **上下文 / prompt 组装** | `docs/CONTEXT-WINDOW.md` | 有硬上限和压缩阶梯，别绕过它直接拼 messages |
| **人设 / 心情状态** | `docs/PERSONA.md` | 人设有关键条款测试守着；心情是跨消息状态，要落盘 |
| GUI / 协议 | `docs/GUI-PROTOCOL.md` | **先改契约再改实现**，反过来必然分叉 |
| MCP 工具 | `docs/MCP.md` | 工具描述是给 AI 看的，措辞即行为 |
| 微信版本适配 | [RVA-ADAPTATION.md](RVA-ADAPTATION.md) | 定位流程与版本兼容矩阵，别硬猜 RVA |

**遇到「这地方为什么这么写」时，先查 [试错记录索引](docs/LESSONS.md)。**
27 个案例都是真的踩过，大部分看起来反直觉。

## 构建与验证

PowerShell 7 日常入口 `./dev.ps1`，见[开发环境](docs/engineering/development.md)。`setup` 只在准备环境时使用，`benchmark` 测量 HEAD，未提交改动不计入结果。

```powershell
cmd /c "build.bat test"                    # 全部测试，全过才算改完（最近数量见 PROJECT-STATE.md）
cmd /c "build.bat build --release --workspace --locked"  # 可复现发布构建
cmd /c "build.bat check"                   # 快速类型检查
powershell -ExecutionPolicy Bypass -File ci.ps1 -Offline  # 本地 CI（fmt + clippy + check + test + cargo-deny）
```

**`build.bat` 是唯一入口** —— 它会用 vswhere 找 vcvars64 设置 MSVC 环境（找不到时沿用已有环境）。
`build.bat test` 会为当次运行隔离临时目录与限流配置。直接跑 `cargo` 会绕过隔离，还可能找不到链接器。真实环境测试须单独授权，禁止整批运行忽略用例。发布、签名与校验清单见 [发布 runbook](docs/RELEASE.md)。

**构建前要先停掉运行中的 exe**，否则 `target\\release\\*.exe` 被占用，
报一个看不懂的 `拒绝访问 (os error 5)`。新版正常停止后台 engine 用 `wxlink engine stop`（或 `wxlink-ctl shutdown`），它会清理快照并卸载常驻 DLL；不要用 `taskkill /F` 强杀（强杀只靠 owner 句柄看门狗兜底卸载，跳过快照清理）。未经用户授权不要停用户正在运行的 engine/GUI。

### 验证门槛

- **零警告**。`cargo build` 有任何 warning 都不算完成
- **改 UI 必须截图自证**。eframe 的截图 API 抓不到浮动窗口，
  用 Python + ctypes `PrintWindow(hwnd, hdc, 2)`（PW_RENDERFULLCONTENT）
- **改协议必须同时改契约文档和契约测试**。这个项目已经分叉过一次

## 代码风格

**注释写「为什么」，不写「是什么」。** 代码本身能说清是什么。
每条不明显的设计决策都要留一段说明它避免的坑 —— 这是这个项目最有价值的部分。

**不要在文档里重复实现细节。** `docs/` 讲原理，`AGENTS.md` 讲约束，
代码讲实现。三处重复必然分叉。

**中文注释、中文日志、中文错误信息。** 用户是中文用户，
错误信息里带一眼能看懂的下一步动作。

## 当前状态

**动手前先读 [PROJECT-STATE.md](PROJECT-STATE.md)。**
里面有：跑的是哪个版本、引擎和 bot 现在什么状态、最近改了什么、
已知未修的 bug、下一步待办。

历史与分支在本地 git 仓库里；那份文件仍是跨会话进度的汇总。
改完东西记得更新它。
