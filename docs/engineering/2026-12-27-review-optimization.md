# 2026-12-27 多角度全面审查与三波工程化优化报告

> 范围：整个 23-crate Rust workspace（微信 4.x 零注入只读快照 + 单点注入 engine + MCP + GUI + Bot + 防撤回/本体增强 Qt 叠加层）。
> 方式：10 个并行只读审查维度（约 120 条带精确行号发现，另附 60 余条「核实合理、不要误改」清单防误伤）→ 3 波共 30 个并行实现任务（写文件白名单经脚本校验两两零交集）→ lead 统一 `build.bat` 小步验证修绿。
> 状态：**代码全部在工作区完成并全量验证通过；未 git commit；未重链或替换线上 `target/release`；未停止或重启线上 engine（PID 15520）、GUI（PID 23352）与 5 个 `Weixin` 进程；未改用户 `profiles/4.2.1.57.toml` 原始配置字节与 `Cargo.lock`。**

## 1. 十个审查维度与覆盖重点

| 维度 | 重点对象 | 典型发现类别 |
|---|---|---|
| 1. GUI 桌面端 | `dto.rs` 容错、`view/config` 保存门禁、`state` 忙状态、`view/catalog.rs` 左栏长列表、图标缓存 | `null` 击穿整体 DTO 静默假离线、`unwrap_or_default()` 假冲突、图标每帧重解码、提前标脏屏蔽手动搜索、分页乱序覆盖 |
| 2. Engine 调度与 Bot 监督 | `engine.rs` `status`/`bot_status`/`Broadcaster`/发送保全、`read_pool.rs` 回退、`supervisor.rs` 快照、`control_server.rs` 停机 | 主线程 1Hz 重复 TOML/配额文件锁/草稿解析、无界广播拖垮 OOM、慢消费者队头阻塞、坏池回落主线程跑慢 SQL、半帧客户端让停机永久卡死 |
| 3. 本体增强与防撤回热路径 | `ui_enhance.rs` 缓存/DP/会话识别/角色、`recall.rs` 桥接状态机/profile 读写、payload `qt_ui.rs` | 一拍 3 次重建 `MsgMatchCache`、O(N²) 锚点扫描与 DP 每行分配、`roles_for` 把 SQL 失败空结果缓存 5 分钟、`stop_pending` 假停放、`.bak` 无限堆积、`ptrs_contains` O(N) 线性扫 |
| 4. 只读快照 / SQL / WAL / 密钥 | `service.rs` `read_messages`、`live_read.rs`、`cipher.rs` WAL、`wechat.rs` 跨进程调用 | 无 WHERE 跨分片扫 `Msg_` 且对全表 `hex(message_content)` 排序、缺 key 分片每次 `copy_stable` 复制重扫、全表 WAL 解析、昵称缓存无账号/无 TTL、源目录 `sources()` 绕过 TTL 每次递归遍历 |
| 5. 消息 / 媒体 / 归档 / Vault / Catalog | `sqlguard`、`xml.rs` `unescape`、`MediaIndex`、`.wxarc`、`recall_sync`、`favorites.rs`、站点分页 | 实体 6 连 `replace` 重复分配、`immutable=1` 无锁读可变撤回归档、未变基线全量 upsert、`AUTOINCREMENT` 被 `INSERT OR IGNORE` 空转烧号、A→B→A 版本还原误判不唯一、深分页 O(N²)、增量媒体未去重先重复解密 |
| 6. Bot 会话 / LLM HTTP / SSE / 配额 | `ChatModel::complete`、`http.rs` WinHTTP 与 SSE、`session.rs`、`draft.rs` | 按值传 `req` 每轮深拷贝全量 prompt/base64 图、不区分改动字段重建 runner 清熔断取消在飞、每次新建 WinHTTP session 丢 keep-alive、4MiB 长行 SSE O(N²) 扫描、`draft` 无变更也 fsync 重写 |
| 7. MCP / 推送 / 管道 IPC | `wxlink-ipc` 帧与命名管道、`push.rs`、`io_bus.rs`、`tools.rs`、`engine_client.rs` | `frame.rs` `flush()` 触发 `FlushFileBuffers` 持锁跨进程等管道、`code 2` 盲等 2s、MCP UIA 同名绕过白名单、`ping` 排在大慢工具后、错误结果 JSON pretty 序列化 |
| 8. payload / probe / inject / common | `recall_hook` 卸载、`patch_call_rel32`、`ops.rs` 查询/导出、`profile.rs`、`crash.rs` panic hook | 卸载 `!INSTALLED` 跳过在途归零、E8 4 字节非原子写与失败不回滚、查询 SEH 退栈泄漏 `stmt` 与缓冲、`Op::Export` 删调用方已有文件与 `t_probe` 污染、宿主 panic hook 首行落盘前先 Backtrace/分配/`eprintln!` |
| 9. CLI / UIA / 备份 / Doctor / Vault | `cmd/send`、`export_chat`、`install`、`chat.rs`、`time.rs`、UIA 发送确认 | 发送/卸载/取消失败仍退出码 0 谎报成功、`install` 清单发布失败不回滚且 `CleanGuard` 删备份后重启半新半旧 engine、幂次日期 `2024-02-30` 静默归一化、PowerShell 双引号排除路径被 `$` 展开 |
| 10. 构建 / CI / Cargo / 文档契约 | `Cargo.toml` `[profile.dev]`、`build.bat`、`ci.ps1`、`.ps1` 编码、`doc_lint`、`.github/workflows/ci.yml` | `target/debug/incremental` 膨胀超 100GB、`debug=2` PDB 16.6GB、`WXLINK_TEST_PIPE` 置空让隔离守卫失效、5 个含中文 `.ps1` 丢 UTF-8 BOM 导致 Windows PowerShell 5.1 解析失败、CI 漏 `screenshot` Clippy 与纯离线测试、`ci.yml` 把十几 GB `target` 打进缓存 |

## 2. 已落地的核心修复（按价值域归类）

### 2.1 防 UAF、防崩溃与微信安全红线（最高优先级）
- **卸载在途归零与 E8 原子改写**（[`recall_hook.rs`](../../crates/wxlink-payload/src/recall_hook.rs)）：`prepare_dll_unload` 去掉 `!INSTALLED` 早退，任何卸载前统一确认 300ms 宽限 + `ACTIVE_CALLS==0` 并回读原 `E8` 与桥页目标确认，防止单次注入时插件已卸载但 detour 栈帧仍在返回；`patch_call_rel32` 用内联汇编 `mov dword ptr [...]` 单条硬件 32 位写（原 `*mut i32` 在未 4 字节对齐的 `call_site+1` 上 `write_volatile` 本身是 UB，且多字节分写存在跨指令撕裂窗口），并增加缓存行边界检查与失败内部回滚确认；桥页改指令保持 `PAGE_EXECUTE_READWRITE` 并检查恢复权限错误；新增 `E8_UNVERIFIED` 闸门。`uninstall_inner` 确认桥页跳回原函数后才清 `INSTALLED`。
- **payload IPC 请求防错配与文件名/id 一致**（[`ops.rs`](../../crates/wxlink-payload/src/ops.rs) 与 [`lib.rs`](../../crates/wxlink-payload/src/lib.rs)）：文件名 id 与 `req.id` 不一致直接拒；响应统一用文件名 id 写，杜绝迟到响应污染同 id 新请求；`ops.rs` 内两处 `unreachable!` 改为返回 `Err`（`panic=abort` 下 `unreachable!` 直接杀微信进程，不经过 SEH）。
- **profile ABI 硬校验**（[`profile.rs`](../../crates/wxlink-probe/src/profile.rs)、[`send.rs`](../../crates/wxlink-probe/src/send.rs)）：`validate_send` 强制 `wxstr_size == 0x20`、`wxstr_sso_cap < 16`（防内联文本被原生析构当堆指针 `free` 触发 `0xC0000374` fast-fail）、`vec_elem_size == 16`、偏移 `checked_add` 防溢出且区间两两不重叠；`validate_sqlite` 强制 `api_table`/`sqlite3_vfs < dll_size`、槽位 `<512`；4 个出厂 profile 全部实测通过并有单测锁定；发送前在裸指针解引用前完成校验。
- **查询字节预算与 SEH 资源收尾**（[`query.rs`](../../crates/wxlink-probe/src/data/query.rs)、[`conn.rs`](../../crates/wxlink-probe/src/data/conn.rs)）：单次查询 32 MiB 字节预算（超预算显式中文 `Err`，不静默截断假装完整结果）；`stmt` 与结果缓冲放内层 SEH 之外，统一 `settle_stmt` 恰好 finalize 一次并让外层 `Vec` 正常析构，根治 AV 退栈泄漏 SQLite 语句/读游标（防止长时间占读游标导致微信写库 `SQLITE_BUSY`）和堆内存；`discover` 裸 `read_volatile` 改为按 64 KiB 块 `ReadProcessMemory` 自读，消除 TOCTOU 访问违例。
- **payload `Op::Export` 文件写入红线收口**：payload 端只接受 `%TEMP%` 下 `wxlink-` 前缀且当前不存在的暂存路径，拒绝删除或覆盖任何已有文件，去掉 `t_probe` 探针表污染；SEH 异常立即失效句柄缓存并中止，普通 SQL 层 `VACUUM INTO` 不支持时按原设计回退 `sqlcipher_export`（失败时顺手 `DETACH` 清理附加库）。宿主 [`cmd/export.rs`](../../crates/wxlink-cli/src/cmd/export.rs) 先在 TEMP 暂存路径接收，成功且明文才移动到用户目标，失败只清本次暂存且非明文/失败返回非零退出码。
- **宿主 panic hook 两段零分配落盘**（[`crash.rs`](../../crates/wxlink-common/src/crash.rs)）：安装时预编码宽路径并在启动时清理旧报告（**不预建空文件污染 TEMP**）；崩溃时固定 16 KiB 栈缓冲 `core::fmt::Write` 零堆分配、单次进入原子守卫，第一段位置/消息/pid/tid 先 `WriteFile` 落盘并直写 stderr 句柄（不抢 Rust stderr 锁），第二段再 best-effort 追加过滤后的 Backtrace——O​OM 或锁内 panic 也能留下最小现场；真实子进程崩溃测试 `panic_hook_writes_a_full_report` 与 `abort_profile_exits_with_fastfail_code` 实测通过。
- **时间、ACL 与 profile 文件纪律**：[`time.rs`](../../crates/wxlink-common/src/time.rs) 严格闰年当月天数与 `HH:MM:SS` 范围、`checked_*` 防溢出；[`win_acl.rs`](../../crates/wxlink-common/src/win_acl.rs) 缓存用户 SID 与私有 SD 字节、修 `LocalFree` 泄漏，每个新 tmp 文件仍照常设私有 DACL；profile 数字 `.bak` 只保留最近 5 个、`bot-config.toml.bak` 只保留最近 20 个（只对新保存生效，严格只匹配纯数字后缀普通文件，不碰 `.bak-manual` 与已有用户文件）。

### 2.2 管道 IPC、MCP 与 Engine 主线程减负
- **命名管道基础层**（[`frame.rs`](../../crates/wxlink-ipc/src/frame.rs)、[`pipe.rs`](../../crates/wxlink-ipc/src/pipe.rs)）：去掉帧写入后 `flush()`（Windows 管道 flush 是 `FlushFileBuffers`，会让服务端持锁等客户端读走全部字节）；`connect_named` 遇 `ERROR_FILE_NOT_FOUND`（code 2）立即返回 `NotRunning` 不再盲等 2 秒（配套在 `BotControlServer::start_on_pipe` 返回前加就绪屏障、GUI 连接在预算内对 `NotRunning` 有界重试，消除启动竞态）；`probe_existing_named` 改用 `WaitNamedPipeW(..., 1)` 非阻塞探测；新增 `recv_timeout` 与 `frame_ready_to_recv`（残帧内部缓冲保留），`CreateNamedPipeW` 设当前用户与 SYSTEM 私有 DACL。
- **MCP 工具与推送**（[`tools.rs`](../../crates/wxlink-mcp/src/tools.rs)、[`push.rs`](../../crates/wxlink-mcp/src/push.rs)、[`io_bus.rs`](../../crates/wxlink-mcp/src/io_bus.rs)、[`engine_client.rs`](../../crates/wxlink-mcp/src/engine_client.rs)）：修复 **UIA 写白名单同名绕过**（必须唯一解析到 wxid 且在 `allow` 内；同名多候选报 `uia_target_ambiguous`；显式 wxid 用精确查询；`allow` 里只写昵称字符串非 wxid 的 UIA 写现在会拒绝）；`ping`/`tools/list` 等轻量请求主线程快路径不被慢 `tools/call` 排队阻塞；管道 `thread_local` 长连接复用 + 响应 id 匹配且**绝不自动重发**写操作；`wx_status` 只发一次 `Op::Status` 透传真实 `read`；推送 ack 后才重置退避、`recv_timeout(500ms)`、跨命名空间轮询公平播种、干净退出零写盘；`list_all` 模板缓存且实时读开关；补全 `wx_backup` 与 `wx_watch_start` 参数描述；`tools/call` 输出紧凑 JSON。
- **Engine 主线程**（[`engine.rs`](../../crates/wxlink-engine/src/engine.rs)、[`read_pool.rs`](../../crates/wxlink-engine/src/read_pool.rs)、[`lib.rs`](../../crates/wxlink-engine/src/lib.rs)）：`status`/`bot_status` 单次加载一次配置、配额与限流状态文件按元数据/短 TTL 缓存、草稿计数按 `(mtime,len)` 缓存、`llm_quota` 与 `billing.quota` 共用同一份配额状态纯组装（单测锁定与 `snapshot_at` 完全一致）；广播改有界 `sync_channel(256)` 单次序列化 `Arc<str>`，慢消费者立即摘出绝不拖垮主线程；连接上限 128、整帧就绪再取锁、watch 重启合并只执行最后一次、`Monitor::drain_bounded` 每轮限量限时零丢失；`BotModels` 固定 2 worker 有界池执行，读池队列断开统一回 `server_busy`（带 `retry_after_ms=1000`）不再回落主线程同步跑慢 SQL；图片保全改常驻单 worker 有界队列替代每图裸 spawn。
- **Bot 监督与独立控制端**（[`supervisor.rs`](../../crates/wxlink-bot/src/supervisor.rs)、[`control_server.rs`](../../crates/wxlink-bot/src/control_server.rs)）：`recent_decisions` 脏标记避免每 50ms 深拷贝 50 条决策；`BotSupervisorHandle` 提供 `is_running()`/`with_snapshot`；`LlmRunner` 改借用版调用。独立控制端用 `recv_timeout(200ms)` 替代 15ms 轮询+残帧阻塞读，连接上限 32，停机统一 2s 预算有界 join（客户端只发 2 字节长度头停住时 `stop()` 仍在 2.5s 内返回，租约与常驻泵正常释放）。

### 2.3 只读快照、SQL 与媒体解密
- **SQL 生成与读取**（[`wxlink-sqlite-guard`](../../crates/wxlink-sqlite-guard/src/lib.rs)、[`service.rs`](../../crates/wxlink-core/src/service.rs)）：`sqlguard` 词法零分配且 `ensure_limit` 只认括号深度 0 的顶层 LIMIT；`read_messages` 内层子查询先 `ORDER BY ... LIMIT` 再做 `hex(message_content)`，不再对跨分片全表每行算 `hex` 排序；新增 `read_messages_skip_display`（初筛不解析昵称）与 [`TurnStamp`/`read_turn_stamps`](../../crates/wxlink-core/src/service.rs)（草稿新鲜度只查 4 个轻量列，SQL 层不读 `message_content`，草稿新鲜度判定与旧版 1 万组 fuzz 对拍一致）。
- **只读快照后端缓存与密钥/WAL**（[`live_read.rs`](../../crates/wxlink-core/src/live_read.rs)、[`cipher.rs`](../../crates/wxlink-core/src/cipher.rs)）：`sources()` 走 30s `SOURCE_INDEX_TTL` 源索引缓存、按名查询未命中仍即时补扫；实例级 `OnceLock` 固定 `source_dir`/`account_root`（失败 `None` 不缓存可重试），消除单次 backend 中途跳账号和每次全账号遍历；内部 `caches`/`source_paths` 键改为完整源路径防不同目录同名分片串库（对外 `Discover` 仍返回 basename 不变）。WAL 流式扫描与前缀 SHA 只算一遍、128 页批处理、临时文件 RAII 清理；缺 key 分片 30s 负缓存与无 key 分片不做 `copy_stable`；昵称缓存带账号维度与 10min TTL 且命中不再落盘复制；`WatchSession` 停止立即唤醒 `wake_tx` 且 `Drop` 停线程。

### 2.4 本体增强绘制与防撤回桥接（线上开启功能的热路径）
- **绘制匹配与 DP**（[`ui_enhance.rs`](../../crates/wxlink-engine/src/ui_enhance.rs)）：`MsgMatchCache` 跨拍复用（按 `(db,local_id,create_time)` + `body` 原文全等校验）且拍内只构建一次共享给对齐/置信/评估；`score_norm` 迭代器比较零 `Vec` 分配、分隔条判定零分配、满分提前 `break`；置信锚点预计算前后表把 O(N²) 降为 O(N)；DP 双缓冲交换复用。稳态指纹（settings 6 键 + 可见行几何/文本/角标 + 左栏文本）未变且 `<5s`、无 skipped 时整拍跳过读库/DP/同步（每 5s 强制全量兜底），清空标签路径同步失效指纹。Rust 内 2,050 组黄金 fuzz 对拍 + Python 30 万组分隔条、4 万组 DP/置信对拍全部零偏差。
- **标签同步严格全量语义**（与 [`qt_ui.rs`](../../crates/wxlink-payload/src/qt_ui.rs) 双端协同）：宿主只在全量 `tags` 相等且 clean 且 `<5s` 时**整拍跳过整个 `QtSyncEnhance` IPC**，调用时永远传全量标签（`payload` 语义不在期望集合里的标签会删，绝不能传子集）；`skipped==0` 才更新缓存；payload 泵线程另有 `≤80` 条有界缓存校验「几何与上次成功文本都相同才跳 `CMD_UPDATE`」，防 UAF 的现场父行/活动树/y 漂移复核一行未删。`ptrs_contains` 改哈希 O(1) 查询、类名/`objectName` 比较零分配、`clear_all_badges` 单趟树遍历。
- **会话识别退避与角色查询**：会话识别连续失败按 2/4/8s（上限 10s）退避、可见行/左栏文本指纹一变立即清零重试；`search_contacts` 用标题去重限每轮 ≤6 次；`roles_for` SQL 失败不再缓存空结果 5 分钟（3s 退避 + 旧值兜底，按 session 缓存最多 8 群）；无角标稳态不再每 5s 发空同步。
- **桥接状态机**（[`recall.rs`](../../crates/wxlink-engine/src/recall.rs)、[`recall_guard.rs`](../../crates/wxlink-core/src/recall_guard.rs)）：增加 `stop_pending` 修「`WaitOld` 后改回原配置永久假停放」（心跳自卸后 `Keep` 停放不自动重注红线保持不变）；spawn 失败才置 `applied_key` 并加 5s 退避（手动保存立即重试）；`unsafe_unload_refused` 驻留告警不再被 `installed:false` 覆盖；profile 内容未变跳备份跳写盘但返回 `saved:true` 并照常触发重武装 parked；写盘加 `sync_all`；`profile_recall_get` 一次读盘单次解析且保留 `[recall]` 坏 `[ui_enhance]` 好的分段容错；0.3s 心跳 `drain` 全程不动。

### 2.5 LLM HTTP / 会话 / 状态账本
- **HTTP/SSE 与模型调用**（[`http.rs`](../../crates/wxlink-ai/src/http.rs)、[`model.rs`](../../crates/wxlink-ai/src/model.rs)、[`llm_runner.rs`](../../crates/wxlink-assistant/src/llm_runner.rs)）：默认 HTTPS 路径复用全局 WinHTTP session（连接池挂在 session 上，跨请求复用底层 TCP/TLS keep-alive；SplitRelay 本地临时 named proxy session 绝不缓存，各请求独立 `req` 超时互不污染）；三处 SSE 循环统一用 `SseLineScanner` 游标缓冲（只扫新增字节 O(N)，`<1.2x` 扫描字节计数有单测证明，4 MiB 上限边界精确）；`ChatModel::complete(&CompletionRequest)` 借用化消除整份 prompt/base64 深拷贝，SSE chunk 用 `Cow` 借用；`update_from_llm` 按配置指纹幂等跳过无关字段变化，保留 401/429 熔断与指标、不取消在飞请求、不腰斩分段发送。
- **会话与草稿**：[`session.rs`](../../crates/wxlink-assistant/src/session.rs) 按影响面精细取消在飞任务、按需重建规则缓存、惰性估算 prompt token；[`draft.rs`](../../crates/wxlink-assistant/src/draft.rs) 无变更不 fsync 重写且按值移动落盘；`state` 限流合并去 O(N²) 与多 `HashMap` 分配、读路径共享锁、无变更 `update_dirty` 跳写（160 个跨进程共享计数测试原样通过）。

### 2.6 Catalog、Vault、媒体、导出与备份
- **Catalog**：`upsert_message_tracked` 全部 `prepare_cached` 字面量 SQL、游标首中即停不物化 50 行；无 ASCII 字母关键词走不带 `lower()` 的 `instr` 严格等价快路径；MCP 会话分页下推 SQL（关键词含非 ASCII 保留 Rust 精确 `to_lowercase` 过滤并与旧版 560 组对拍）与 `has_conversation` 替代全量物化；站点导出改 keyset 游标分页（游标按截断后最后一条推进，5123 条高密度平局对拍零重零漏），`detail_json` 混类型字段容错保留。
- **外部导入与媒体**（[`external.rs`](../../crates/wxlink-catalog/src/external.rs)、[`wechat.rs`](../../crates/wxlink-catalog/src/wechat.rs)、[`media/lib.rs`](../../crates/wxlink-media/src/lib.rs)）：通用 JSON 导入去 `arr.clone()` 单份 DOM 按值消费、`detail_json` 统一写 `map<string,string>`；跨会话共享全局 `file`/`video` `MediaIndex` 只扫一次；图片查找只取首候选免克隆整 Vec、`walk_files_bounded` 用 `file_type()` 去双 `stat`、明文 `.dat` 走 `fs::copy` 零大缓冲复制。
- **撤回归档与 Vault**：`recall-archive.sqlite` 读者改为普通只读 `query_only`（去 `immutable=1`，尊重回滚 journal 锁，无 `-wal/-shm`、不改文件 SHA），并发读写压力测试 0 `malformed`；未变行跳过 `upsert`；**修 `AUTOINCREMENT` 表上 `INSERT OR IGNORE` 空转烧 `sqlite_sequence` 序列并写脏页的隐患**（改 `INSERT ... SELECT ... WHERE NOT EXISTS`，带 `sqlite_sequence` 不变断言与文件 SHA 不变测试）；`query_recalls` 只读事务内条件下推分页；`restore_media` 单遍边写边哈希、A→B→A `--version` 按唯一 SHA 集合判歧义；朋友圈单 `tid` 直查失败回退原路径；收藏列下标预解析、`item_type`/`update_time` 过滤前移且不破坏全序分页。
- **导出与 `.wxarc` 备份**（[`export.rs`](../../crates/wxlink-core/src/export.rs)、[`archive/export.rs`](../../crates/wxlink-archive/src/export.rs)、[`backup.rs`](../../crates/wxlink-archive/src/backup.rs)）：增量追加 `INSERT` 按 `PRAGMA table_info` 实际列名映射（兼容 `local_id_2`/`sender_id`/无 `_shard` 旧表）且循环外 prepare 一次、错误 `?` 传播整体回滚不虚报 `new_rows`；追加已有库不再开 `journal_mode=MEMORY`/`synchronous=OFF`；非增量覆盖先写同目录 `.building-*` staging 完成 `enrich` 后 `MoveFileExW` 原子替换，取消/失败绝不动原目标；离线增量导出只对 `novel` 记录做媒体解密/复制（5 种格式计数 mock 证明第二次无新增时媒体 resolver 调用 **0 次**）；PBKDF2 复用 `base_mac.clone()`（RFC 7914 向量验证），分块加解密缓冲复用；`pack_repo` 持 `RepoLock` 且排除根 `.staging`/`.run.lock`（解包目录立即能拿锁运行）；`restore` 单遍 `create_new` 复制+哈希+`sync_all`；`dbbackup run` 未变跳过检查 `objects/<sha>.db` 存在且大小完整（缺失或截短自动补齐）。
- **XML / CSV / Markdown**：[`xml.rs`](../../crates/wxlink-message/src/xml.rs) `unescape_into` 单遍左到右扫描直写目标缓冲（无 `&` 零额外 String 分配），30,000 组实体汤 fuzz + 2,000 组非法 UTF-8 字节对拍旧 6 连 `replace` 全等；`normalize_embedded_xml` 保留原门槛并单遍化（20,000 组 fuzz 对拍）；[`formats/lib.rs`](../../crates/wxlink-formats/src/lib.rs) CSV 直写与 Markdown 链接路径单遍编码对拍全等、`sort_records` `sort_by_cached_key` 预解析 `local_id` 保稳定顺序。

### 2.7 CLI、UIA、GUI 与构建/CI 工程门禁
- **CLI 诚实退出码与安装事务**（[`chat.rs`](../../crates/wxlink-cli/src/cmd/chat.rs)、[`recall_guard.rs`](../../crates/wxlink-cli/src/cmd/recall_guard.rs)、[`export_chat.rs`](../../crates/wxlink-cli/src/cmd/export_chat.rs)、[`install.rs`](../../crates/wxlink-cli/src/cmd/install.rs)、[`defender.rs`](../../crates/wxlink-cli/src/cmd/defender.rs)）：发送 `ok:false`、卸载未完成、角标同步/清理失败、`export-chat` 取消/无报告结束/`job_id` 不符统一非零退出（保留 stdout 诊断 JSON），导出轮询加 30 分钟总上限；`install` 将文件替换、陈旧清理、manifest 发布整体进一个事务步骤，失败在删备份和重启 engine 守卫前用同目录临时文件原子回滚，回滚有失败时如实报告不谎称「已回滚」；Defender 排除路径改 PowerShell 单引号字面量防 `$` 变量展开扩大排除范围。
- **UIA 安全与性能**（[`wxlink-uia/src/lib.rs`](../../crates/wxlink-uia/src/lib.rs)）：`pack_xy` 负坐标补码；`looks_like_time` 严格时钟/日期格式（URL 和 `备注: 1:2` 不再误判）；`RawNode` 记录 `depth` 切子树切片省第二次全子树 COM 遍历；发送确认每拍只读一次快照并抽纯函数 `eval_send_confirm`（同文可见计数需超基线；切会话/草稿被改/超时外状态一律 `SendUncertain`，只有超时后原草稿仍在且按钮可用才 `StateMismatch`）；`history` 加 30s 总预算与 5s 回滚预算。文档 [`docs/UIA.md`](../../docs/UIA.md) 已同步。
- **GUI 状态与渲染**（[`dto.rs`](../../crates/wxlink-gui/src/dto.rs)、[`view/catalog.rs`](../../crates/wxlink-gui/src/view/catalog.rs)、[`net.rs`](../../crates/wxlink-gui/src/net.rs) 等）：状态子块和 `version_dir` 遇 `null` 降级默认不击穿整体；配置窗口图标 `OnceLock` 缓存；配置保存状态分 `loading`/`validating`/`saving` 并在未加载完成时禁用保存（截图已自证 loading 阶段保存按钮正确置灰）；`ConfigSave`/`ProfileRecallSave` 去掉 `unwrap_or_default()` 假冲突改诚实解析错误；区分后台刷新与显式 Reload 防覆盖脏草稿；picker 只在发出查询成功后标记已查并按 keyword 对账；档案左栏 `show_rows(54.0)` 虚拟化 + 「全部会话」行置顶固定（截图自证无重叠错位）。**另修复 `NetOptions::default()` 原硬编码 `pipe_name()` 忽略 `WXLINK_TEST_PIPE` 的问题**，统一改 `active_pipe_name()`（不设环境变量时与原来完全相同）。
- **构建/CI/脚本编码与测试隔离**（[`Cargo.toml`](../../Cargo.toml)、[`build.bat`](../../build.bat)、[`ci.ps1`](../../ci.ps1)、[`architecture.ps1`](../../scripts/architecture.ps1)）：
  - 5 个含中文的 `.ps1`（`ci.ps1`、`dev.ps1`、`architecture.ps1`、`benchmark.ps1`、`inventory.ps1`）原丢失 UTF-8 BOM，导致 `AGENTS.md` 推荐的 `powershell -ExecutionPolicy Bypass`（Windows PowerShell 5.1）按 GBK 解码报语法错；已全部补回 BOM、[`.editorconfig`](../../.editorconfig) 设为 `[*.ps1] charset = utf-8-bom`，并在 [`doc_lint.rs`](../../crates/wxlink-mcp/tests/doc_lint.rs) 新增「含非 ASCII 的 `.ps1` 必须带 BOM」自动回归测试。
  - `[profile.dev] debug = 1`（保留行号表，去掉局部变量/完整类型 CodeView）；`build.bat test` 设置非空唯一 `WXLINK_TEST_PIPE=\\.\pipe\wxlink-test-<r>-<r>` 让所有检查该变量的隔离守卫生效，临时目录 `rmdir` 重试且不覆盖测试退出码，`test` 不在第一个参数时报 exit 2 拒绝无隔离运行，`metadata`/`tree` 走快速通道；`paths.rs` 单测改为纯函数断言不再依赖环境变量未设置。
  - `ci.ps1` 补齐第 5 组 `screenshot` Clippy（移入 `-LintOnly` 也覆盖的范围）和 `wxlink-message`、`wxlink-engine` 纯无默认特性测试（这两批离线测试此前 CI 从不运行！），去掉零增益重复的 `check --workspace` 与 `test -p wxlink-assistant`；`doc_lint` 去掉裸硬编码 40 改动态核对（工具仍严格 **40 个**），链接提取跳过代码块并支持尖括号包裹的带空格路径；`README.md` 空闲自卸残句与「当前基线 933」表述、`docs/RELEASE.md` 统一入口措辞已对齐；`ci.yml` 缓存去掉超大 `target`。

## 3. 磁盘治理与实测体积对比（硬数字）

- **接手前膨胀状态**：`target/` 高达 **173.09 GB**（仅 `target/debug/incremental` 就 **107.64 GB**、`deps` 56.16 GB），C 盘可用空间只剩 **112.87 GiB**。原因是此前大量裸 `cargo`（未走 `build.bat` 或带 `CARGO_INCREMENTAL=1`）和多组 feature 哈希产物累积，Cargo 从不自动清理旧指纹文件。
- **安全清理**：确认无 cargo/rustc 进程在跑后，只删 `target/debug/incremental` 与 48 小时前过期 `deps` 产物，保留当前有效缓存与线上 `target/release` 不动，立即释放 **123.05 GiB**（C 盘可用升至 235.92 GiB）。此后所有编译统一 `build.bat` 入口并强制 `CARGO_INCREMENTAL=0`、`CARGO_BUILD_JOBS=12`（32 核机器 32GB 内存防止 32 个 `opt-level=1` rustc 并发撑爆内存），增量目录全程未再增长。
- **`debug = 1` 实测效果**（`debug = 1` 全量重编后统计）：
  - 单个 `wxlink_gui` 测试 PDB：**161.8 MiB → 49.4 MiB**（缩减约 **69%**，行号表完整保留，崩溃 `Backtrace` 行号测试 `live.rs` 全过）；
  - 新 profile 下 63 个活跃 PDB 合计 **1.07 GiB**、235 个活跃 rlib 合计 **0.86 GiB**；
  - 清掉切换 profile 后不再被 Cargo 引用的 425 个旧 PDB + 554 个旧 rlib 共 **24.61 GiB** 后，实测 `target/debug` 从原 26.9 GiB 降到 **8.86 GiB**，清后 `check --workspace --all-targets --locked` 0 重编报错通过；
  - 最终封板 CI 后 `target/` 总大小仅 **16.34 GiB**（接手时 173.09 GB），C 盘可用空间 **243.32 GiB**（接手时 112.87 GiB，多出 **130.45 GiB** 可用空间）

## 4. 验证矩阵与实测结果

| 验证项 | 基线（改动前实测） | 最终结果（工作区实测） |
|---|---|---|
| 官方完整入口 `ci.ps1 -Offline`（含 `--frozen`） | 通过（历史快照记载 CI 合计 2058 通过） | **退出码 0**，`--frozen` 零 `Cargo.lock` 改动通过，`Cargo.lock` diff 为空 |
| CI 内全部测试段累计通过数 | 2058（历史记录） | **2186 通过 / 0 失败**（81 个测试套件行） |
| 默认 `build.bat test --workspace` | 1472 通过 / 0 失败 / 28 忽略（62 套件） | **1698 通过 / 0 失败 / 28 忽略**（62 套件，净增 **226** 个默认测试用例） |
| Clippy 组数与零警告 | 4 组（漏 `screenshot`） | **5 组全过 `-D warnings`**（补进 `ci.ps1` 默认 CI） |
| `wxlink-message` / `wxlink-engine` 纯无默认特性测试 | 不在 CI 中执行 | 已纳入 `ci.ps1` 并全过（离线矩阵另含 8 组全绿） |
| 依赖与架构边界 `architecture.ps1 -Offline` | 通过（PS7） | **Windows PowerShell 5.1 与 pwsh 7 下均 exit 0**（23 模块 + 7 离线树 + payload 禁入） |
| Windows PowerShell 5.1 执行 `ci.ps1 -Offline -LintOnly` | **失败**（`ci.ps1` 无 BOM 被 5.1 按 GBK 解析报语法错） | **退出码 0**（5 组 Clippy 在 5.1 下真跑全过） |
| `cargo deny --offline check` | 通过 | **通过**（advisories/bans/licenses/sources 全 ok） |
| `doc_lint` 与 `doc_contract` | 通过 | **全过**（含新增 BOM 门禁测试与链接提取测试；40 个 MCP 工具、23 crate 不变） |
| UI 截图自证（不碰线上 GUI） | — | 离线 demo 截档案页/备份页 + 隔离测试管道 demo 用 `PrintWindow(PW_RENDERFULLCONTENT)` 截 `WxLink 配置`「微信本体增强」页，人工读图核查零重叠、loading 禁保存生效；demo 子进程均已关闭 |

纯内存基准（项目自带 `perf_bench.rs`，仅跑该文件内 4 个合成数据用例，未运行任何真机 `--ignored` 测试）：`estimate_tokens` 390 KiB 中英混排文本吞吐 **1525 MB/s**；上下文预算组装紧预算（12k）平均 **1.27ms/轮**、极紧预算（3k）平均 **0.39ms/轮**、宽松预算（150k）平均 **0.76ms/轮**；`RuleSet` 预编译后纯匹配单次约 **1µs**。

## 5. 需要用户知悉的行为变化

1. **线上二进制尚未替换**：当前运行的 `wxlink-engine`（PID 15520）、`wxlink-gui`（PID 23352）和微信内常驻载荷仍是旧 release 二进制；本轮按红线**没有停线上进程、没有重链 `target/release`**。若要上线这批优化，请在方便时执行 `wxlink engine stop`（优雅停机，让常驻泵还原 E8 并自卸），再执行 `cmd /c "build.bat build --release --workspace --locked"` 后启动新 engine/GUI（或运行项目既有安装/更新流程）。
2. **UIA 写白名单收紧（默认 `enable_uia_write=false` 不变）**：`allow` 中必须写 **wxid**（或 `*`，仅测试环境用 `*`）；只写昵称字符串的非 wxid 条目在 UIA 写路径会返回 `not_allowed`；昵称命中多个候选会话时拒绝写入并返回 `uia_target_ambiguous`。
3. **卸载多约 300ms 安全宽限**：普通单次注入卸载/收尾前统一等 300ms 宽限并确认在途调用归零，换取杜绝 detour 返回途中 `FreeLibrary` 的 UAF 风险。
4. **profile 目录名与 `.bak` 约定**：`ProfileSet::load_dir` 现在跳过文件名 stem 与内部 `weixin_version` 不一致的 `.toml`（官方 `<版本>.toml` 命名不受影响；自定义改名副本不会被目录枚举加载，但按版本主路径直读仍走原逻辑）。自动保存产生的纯数字后缀 `.bak` 此后最多保留最新 5 个（profile）/ 20 个（bot-config），**已有用户手工/历史备份不会删除**。
5. **CLI / IPC 行为收紧**：CLI 的发送 `ok:false`、卸载失败、`export-chat` 取消或异常结束等现在退出码非零（stdout 诊断报告仍照常输出），依赖「看退出码判成败」的脚本从此更准（原来误判成功的场景现在会正确告警）。`payload` 内部 `Op::Export` 只接受 TEMP 下不存在的 `wxlink-` 暂存路径（协议内唯一调用方 CLI 已配套改好；外部脚本若手工构造 `Op::Export` 直传用户目标路径需改为调 CLI 或先传 TEMP 暂存路径再自行移动）。
6. **新分片出现在 `Op::Discover` 全量枚举列表的时延**：源目录列表统一走 30s TTL 缓存后，仅凭 `Discover` 全量枚举发现**全新文件名分片**（如新出现的 `message_4.db`）最多延迟 30s；按分片名/路径直接读取新库因保留缓存未命中立即补扫仍是即时发现。

## 6. 未强行改动 / 留作后续的项目与原因（避免过度设计和高风险变更）

- **UIA `CacheRequest` 批量缓存属性**：能减少 COM 往返，但微信 Qt 自定义 UIA 节点对缓存请求的兼容行为需要真机核对；本轮未做未经验证的真机注入/UIA 测试，故不动这部分底层调用链。
- **`live_read` 全局 `state` 大锁跨重 I/O 拆分**：要把「锁内规划、锁外复制/解密、回锁发布」做对需要重写缓存退休与在飞去重不变量，风险高；本轮已通过 TTL、账号根固定和键路径化消掉绝大多数重复目录遍历与串库风险，大锁粒度拆分留作专门的并发专项。
- **Engine 主线程物理发送 `execute_send` 迁入专用发送线程**：会改变审批/投递/心跳响应的时序，超出「低风险顺手优化」范畴；本轮已把主线程其它重 I/O（读池、导出保全、配置/配额/草稿解析、序列化广播）剥离到足够薄，主循环最坏阻塞显著降低。
- **独立 `wxlink-bot` 进程 `host_ctl.rs` 的草稿新鲜度轮询**：该处测试注入闭包签名直接绑定 `Vec<MessageRow>`，改类型会连带重写大量测试 mock；线上用户 bot 当前为 `enabled=false`，engine 内路径已完成轻量列优化，独立 bot 进程这项保留原样。
- **外部 `.json` Auto 导入失败回退二次解析**：底层把 I/O、语法错与格式错统一抹平成字符串错误，为省一次解析靠字符串猜测会改动错误文案契约，故保留原行为。
- **导出请求 300s 超时未压到 60s**：`AGENTS.md` 的「单次实验 ≤60s」针对探针实验，而明文大库 `sqlcipher_export` 正常需要更久，贸然压短会误杀大库导出，故保留原有超时。
- **MCP push 断线窗口 `Op::Read` 补读**：可能改变推送去重与顺序语义，留作单独的功能设计，不在性能优化里偷塞。

## 7. 第 4 波：继续优化性能（2026-12-27 下午，纯性能与等价去分配专项）

> 安全与范围边界：本轮只改工作区源码并全部走 `build.bat`（强制 `CARGO_INCREMENTAL=0`、`CARGO_BUILD_JOBS=12`）验证 `target/debug`；**未停止、未注入、未重启线上进程，未重链 `target/release`**。23 个 crate 与 40 个 MCP 工具不变，`Cargo.lock` 保持 **0 行 diff**，用户 `profiles/4.2.1.57.toml` 保持用户自己的 `2 insertions, 2 deletions` 未动，未 `git commit`。
> 所有性能数字均在本机以**单线程串行 `--nocapture`** 实测或仓库自带 [`perf_bench.rs`](../../crates/wxlink-assistant/tests/perf_bench.rs) 跑出（非并行混跑估值）；纯内存/合成夹具基准均带新旧结果全等对拍断言，上下文基准额外核对输出指纹 `fp` 逐位一致。

### 7.1 上下文预算与规则匹配（`perf_bench` 前后实测与指纹证明）

改前基线在本波开工前同一台机器实测一次，改后回退掉两个负优化后跑最终一次：

| 指标（`perf_bench` 纯内存合成夹具） | 第 4 波改前基线 | 第 4 波最终实测 | 变化 | 输出等价证明 |
|---|---|---|---|---|
| `RuleSet::for_target` 500 关键词+500 包含构建单次耗时 | **93.12 µs**（另一轮同机基线 97.4 µs） | **29.88 µs** | **快约 3.1x（省 67% 时间）** | 2,000 随机配置 × 200 探测对拍 + 恒 0 哈希碰撞链全字节比对测试全等 |
| 规则预编译后纯匹配单次 | 849 ns | **786 ns** | 略快/持平 | 同上 |
| `context_builder` 紧预算 12000（强制大量丢背景收口） | **1.149 ms/轮** | **0.549 ms/轮**（串行复测 0.566 ms） | **快约 2.09x** | `fp = 0d7edade85884424` 与改前**逐位一致** |
| `context_builder` 极紧预算 3000（深度收口循环） | **0.3457 ms/轮** | **0.1829 ms/轮** | **快约 1.89x** | `fp = 90a4db2f3468974d` 与改前**逐位一致** |
| `context_builder` 宽松预算 150000（无丢弃） | **0.7156 ms/轮** | **0.6168 ms/轮** | 快约 1.16x | `fp = dd9c37a6e119eadb` 与改前**逐位一致** |
| `estimate_tokens` 390 KiB 中英混排吞吐 | 1626.2 MB/s（234.6 µs/次） | **1851.3 MB/s**（206.1 µs/次） | 原快路径保持，本轮生产零改动 | 原 2 万 + 新 10 万 fuzz 对拍全等 |

三个上下文 `fp`（输出内容 FNV 指纹）与改前**逐位一致**，加上 [`context_builder.rs`](../../crates/wxlink-assistant/src/context_builder.rs) 内 3,000 组 LCG 随机请求完整新旧 `build`/`BudgetTokenCalc` 对拍（覆盖极小字符上限、gap 阈值、重名、空 batch、极小 allowance、人设溢出等），证明本轮上下文性能收益**没有以任何 prompt 内容变化为代价**。

### 7.2 各模块纯 Rust / SQL 路径串行实测加速对比

下表「新/旧」均为串行 `--nocapture` 同进程预热后交替计时实测：

| 路径与位置 | 实测旧耗时 | 实测新耗时 | 加速比 | 说明与测试性质 |
|---|---|---|---|---|
| zstd 解压 200 B 小文本（[`parse.rs`](../../crates/wxlink-message/src/parse.rs) TLS 复用 `DCtx` + `with_context` + `&[u8]` 直读） | 11,052.6 ns | **336.7 ns** | **32.83x** | 另一条非串行轮测得 56.95x；消除每次 `Decoder::new` 上下文分配/初始化，16 MiB 上限不动 |
| zstd 解压 4 KB / 64 KB / 1 MB | 20,084 ns / 62,090 ns / 863,697 ns | **2,361 ns / 27,829 ns / 646,123 ns** | **8.51x / 2.23x / 1.34x** | `with_context` 内部 `reset(SessionOnly)` 清掉上一帧失败毒化标记，10 万帧含坏帧 fuzz 验证后续解压不受污染 |
| XML 属性数值 `attr_u64` 借用读取 / `child_or_attr_ref` 零克隆（[`xml.rs`](../../crates/wxlink-message/src/xml.rs)、[`cards.rs`](../../crates/wxlink-message/src/parse/cards.rs)） | 36.6 ns / 54.9 ns | **11.5 ns / 14.2 ns** | **3.19x / 3.87x** | 公开 `attr`/`child_text` 签名与 trim 语义不动，新增 `pub(crate)` 借用取值走新热路径 |
| 快照 SQL 批次跨批复用只读连接（4 分片 × 200 批，[`live_read.rs`](../../crates/wxlink-core/src/live_read.rs) `state.conns`） | 0.744 ms/批 | **0.301 ms/批** | **2.47x** | 完整快照 `Snapshot` pin 与 `state -> conn` 单向锁序严守；`state.conns` 四道清理闸全部落实（20 连跑压测） |
| `run_query` 类型标签编码（去逐格 `text.clone()` 双写，同文件） | 7.39 ms | **5.01 ms** | **1.47x** | `types` 改每行标签串如 `iitb`，与 payload `ops.rs` 对齐：`types` JSON 字节 **1,273,036 → 88,386 B（缩小 14.4 倍）**，总 JSON 2.16 MB → 0.98 MB |
| 原生 `DbResult` 直通 `ReadBackend::sql_batch_db_results` 去 JSON DOM（[`service.rs`](../../crates/wxlink-core/src/service.rs)） | 23.38 ms | **19.52 ms** | **1.20x** | 默认方法返回 `None` 保持非快照后端行为不变；快照后端原生直通 |
| `parse_sql_results` 按值消费 move 字符串去深拷 | 172.77 ms | **94.86 ms** | **1.82x**（另一夹具 1.93x） | 严格保留「`error` 仅字符串才进错误分支、非 object 产空 `DbResult`、非 array 行丢弃」边界语义 |
| `read_messages` / `read_turn_stamps` 先排轻量下标再物化幸存行（同文件） | — | — | 只物化尾部 `limit` 条而非全量候选 | 稳定 `sort_by_cached_key` 按原 `(create_time, local_id)` 排序、`split_off` 保留尾部，与旧参考在 7 档 limit（0..500）下逐字段全等 |
| `SenderMap` 按库分桶 `by_db` + `insert_ref` 借用插入（[`sender.rs`](../../crates/wxlink-core/src/sender.rs)） | 50 万步 28.84 ms（预建字符串基准另测 8.88 ms） | **18.37 ms**（另测 **3.82 ms**） | **1.57x ~ 2.33x** | 消除每个候选元组键 `String` 分配，同值跳过、异值覆盖语义不变 |
| `ReverseMap` / `discover_sessions` 源快照指纹缓存命中（[`discover.rs`](../../crates/wxlink-core/src/discover.rs)） | 未缓存中位 **3.12 ms / 5.63 ms** | 缓存命中中位 **2.5 µs / 28.8 µs** | **约 1247x / 196x** | 不用 TTL 猜新鲜度：仅以源 `.db`/`-wal` 指纹 token 前后一致且非 `None` 为命中前提，任一分片 token 缺失即走原路不缓存 |
| UIA `merge_older_frame` 原地 `drop(known.splice(0..0, ...))` 前插（[`parse.rs`](../../crates/wxlink-uia/src/parse.rs)） | 6.342 ms（100 页滚到 2020 条） | **0.218 ms** | **29.04x** | 消除每翻一页整段历史 `Vec` 重拷，5 万组随机重叠 fuzz 对拍全等 |
| UIA 发送确认文本计数不物化 `Vec<UiMessage>` / `open_chat` 轮询窄状态纯后处理（[`client.rs`](../../crates/wxlink-uia/src/client.rs)） | 220.60 ms / 84.53 ms | **5.45 ms / 0.183 ms** | **40.47x / 纯后处理约 461x** | 线上还省掉每轮 `status()` 的草稿 ValuePattern、按钮 enabled、前台窗口等 COM 调用；`CurrentControlType` 首探针、`set_draft` 两次读树、发送前重读等红线均未动 |
| BSTR 转 `String` 用 `String::from_utf16_lossy` 替代 `Display` | 107.50 ms | **93.65 ms** | **1.15x** | 4 处全改，BSTR 生命周期与 UTF-16 处理等价测试全过 |
| GUI 聊天气泡 `find_target_bubble` 预解析 `lid_num`（[`state/chat.rs`](../../crates/wxlink-gui/src/state/chat.rs)） | 400 气泡 × 10 万次 1,057.2 ms | **25.29 ms** | **约 41.8x** | 消除每次比较 `i64::to_string` 分配，20,000 组边界串对拍全等 |
| GUI `apply_read_response` 两张表改借用键与值引用（同文件） | 3,000 次合计 294.5 ms | **194.8 ms** | **1.51x**（累计轮 1.58x） | 每个 decision 不再克隆 3 次字符串键和值；空 `db` 跨库回退、超时淘汰语义对拍全等 |
| GUI 聊天气泡闭包延迟构造（[`view/chat.rs`](../../crates/wxlink-gui/src/view/chat.rs) `perf_tests`） | 右键菜单关闭预构造 2000 帧基准 | 闭包外零预构造 | 多项子路径 1.12x ~ 151x（未触发 `badge` 悬停场景 **151.9x**） | `egui` 的 `context_menu`/`on_hover_ui` 未打开时不执行闭包；正文 `body()` 深拷贝与 `log_detail()` 只在点击/悬停真正发生时算 |
| GUI 会话行右键/悬停闭包延迟取值（[`view/sessions.rs`](../../crates/wxlink-gui/src/view/sessions.rs)） | 16 行 × 5,000 帧预克隆合计 61.82 ms | **0.378 ms** | **约 163x** | 外壳 `context_menu`/`on_hover_ui` 照常每帧调用不改状态机，字符串与 `dbs` 只在闭包真正执行时构造 |
| GUI Backup 选择器去 `ChatInfo` 深拷贝 + `show_rows` 虚拟化（[`view/catalog.rs`](../../crates/wxlink-gui/src/view/catalog.rs)） | N=2,000 筛选 300 次 **227.0 ms**；无头渲染 30 帧 **243.2 ms（8.11 ms/帧）** | 筛选 **4.09 ms**；渲染 30 帧 **1.16 ms（0.039 ms/帧）** | 筛选 **55.6x**；渲染均帧快约 **208x** | 50,000 组 `Unicode` 小写筛选对拍全等；无头布局测试锁定所有渲染行 `rect.height()` 位级一致、总高度 `content_size.y` 与旧一致 |
| `RuleSet` 字符串池 arena 构建（[`rules.rs`](../../crates/wxlink-assistant/src/rules.rs) `pool: Box<str>` + 碰撞链） | 500+500 无覆盖 79.6 µs；有覆盖 167.6 µs；`from_maps` 74.3 µs | **31.6 µs / 65.2 µs / 30.9 µs** | **2.52x / 2.57x / 2.41x** | 公开方法签名零变化；单块池把约 2,000 次键值 `String` 堆分配减到一次池分配 |
| `build_preview` 去掉重复 `RuleSet::for_target`（[`session.rs`](../../crates/wxlink-assistant/src/session.rs)） | 500+500 规则：普通文本 72.9 µs、精确命中 70.2 µs、斜杠指令 38.6 µs | **40.9 µs / 41.0 µs / 7.6 µs** | **1.78x / 1.71x / 5.08x** | 指令三分支完全不建规则表，`wake_prefixes` 为空直接走 `wake_gate_pass` 短路条件不建表；全字段矩阵对拍全等，`flush_session` 未动 |
| 心情 `state_block_for` / `judge_messages` 去账本 `MoodState` 深拷贝（[`mood.rs`](../../crates/wxlink-assistant/src/mood.rs)、[`mood_store.rs`](../../crates/wxlink-assistant/src/mood_store.rs)） | — | — | 省每拍整棵 `dims`/`facts` 克隆 | `decay` 同值跳过 `insert` 但保留缺键补齐，抽 `render_parts`/`intimacy_text` 共用，借用原账本计算衰减视图；账本序列化前后字节不变断言通过 |
| `context_builder` 预算计数器与标签/清洗去分配（[`context_builder.rs`](../../crates/wxlink-assistant/src/context_builder.rs)） | 紧预算 875.5 µs/轮；极紧 325.2 µs/轮；宽松 582.3 µs/轮 | **519.3 µs / 189.9 µs / 549.8 µs** | **1.69x / 1.71x / 1.06x**（单测对拍参考口径） | 原始 `(cjk, other)` 码点计数严格可加（`cjk + other.div_ceil(4)` 合并到行级会差 1 个 token，已用 3 万 fuzz 验证不踩坑）；`BudgetTokenCalc.compute` 与 `total_tokens` 终检移入 `debug_assert_eq!` 消除 release 白跑；新增 `From<StateBlock>` 按值 move 配合 [`session.rs`](../../crates/wxlink-assistant/src/session.rs) 调用 |

**关于解析缓存 FIFO 的诚实口径**：`MsgParseCache` 从「满 1024 在锁内 `clear` 全清」改为嵌套 `HashMap` 分桶 + `VecDeque` 8192 容量 FIFO（`cap=0` 有保护、覆盖写不增 `len`、空桶及时摘除，3000 步模型对拍全等）。在模拟「450 热键 + 每轮 5,600 候选新键」扫描基准里：旧 1024 全清模型 **热键命中为 0**（每轮热键全被挤掉，线上代价是每条未命中都重新做 XML 解析/zstd 解压）；新 8192 FIFO **4,500 次热查询全部命中**。单看缓存自身簿记耗时旧 50.98 ms vs 新 68.83 ms（纯哈希表簿记慢约 17.8 ms/20 轮），但这个基准**未计入旧缓存未命中导致的数千次解析重算**——线上命中省下的解析/解压成本远高于这点簿记差，因此保留该设计并在此明示两项数字。

### 7.3 顺手修掉或测试抓出的真实正确性问题

1. **时间窗导出「最多只导前 500 行」截断 bug 修复**（[`export.rs`](../../crates/wxlink-core/src/export.rs) `pull_raw_rows_cancellable`）：原时间窗分页 SQL 用 `LIMIT 2000` 并按「返回行数 `< 2000` 即最后一页」判停，但快照后端 `Op::Sql` 有硬上限 `READ_LIMIT=500`，`LIMIT 2000` 实际只返回 500 行就被 `500 < 2000` 误判成最后一页而提前退出——时间窗超过 500 条的消息分片会被静默漏导。修复为 keyset 游标 `(create_time, local_id)` 配 `LIMIT 500` 分页（与原 `ORDER BY create_time ASC` 一致并补同秒 `local_id` 稳定 tie-break，过 `sqlguard` 校验），新增 1,234 行时间窗全量拉取测试断言一行不漏不重且顺序一致（同时断言 SQL 只含 `LIMIT 500`、不再出现 `LIMIT 2000`）。
2. **跨批连接复用与快照退役并发竞态导致孤儿明文 `.db` 残留（新连接缓存引入的竞态，被新并发测试抓出并已根治）**：`live_read` 新增 `state.conns` 连接缓存后，并发执行 `invalidate_snapshots` 时存在如下交错：`invalidate` 先 `state.conns.clear()` 再把仍在借用的快照文件放进 `retired`；随后仍在跑的查询调 `cached_conn` 又**重新打开这个已退役文件的连接塞回 `state.conns`**；等查询结束 `Snapshot::drop` 释放最后一个 `in_flight` 计数并执行 `fs::remove_file` 时，`state.conns` 里刚塞回的句柄还开着该文件，Windows 删除失败且错误被吞掉，产生没人管理的孤儿明文 `.db`。修复位于 `Snapshot::drop` 的 `retired` 分支：在 `remove_file` **之前先 `drop(state.conns.remove(&self.path))` 关闭该路径残余缓存连接句柄**（注意仅限 `retired` 分支，正常未退役缓存快照保留连接跨批复用）。修复后 `concurrent_query_and_invalidate_releases_all_file_handles` 连跑 **20 次 0 失败**，`sql_batch_cached_conn_matches_ref_across_batches_and_invalidate` 连跑 **20 次 0 失败**。
3. **`types` 编码格式对齐与冗余深拷贝清理**：`live_read` 的 `dump_table` 此前 `QueryData.types` 输出与 payload `ops.rs` 的行标签串格式不一致（含逐格重复 `text.clone()`），现统一为与 `dump_cell_to_rusqlite` 消费端一致的每行类型标签串，并补了 `dump_table` → `dump_cell_to_rusqlite` BLOB / INTEGER / TEXT / NULL 端到端还原测试；导出 `export_shards` / `dump_table_page` 也统一改走 `Service::call`（`Op::DumpTable` 在 [`service.rs`](../../crates/wxlink-core/src/service.rs) `Service::call` 内直接分发只读 `current_backend()`，不再绕去载荷通道）。
4. **预先存在的 `ratelimit` 测试约 15% 随机失败定位与修正**（[`ratelimit.rs`](../../crates/wxlink-state/src/ratelimit.rs)）：`try_reserve_prunes_expired_window_across_mirrors_without_resurrection` 在本波曾失败且源码自 03:46 未改，连跑 40 次实测约 5%~15% 失败率。抓失败现场看到期望 `in_long = ...2933915`、文件里实际值 `...2933917`——记录**没有被窗口裁掉**，只因双镜像合并去重 `merge_times_into` 按微秒桶归并浮点时间戳，纳秒小数落在四舍五入边界附近时值差 1~2 个 ULP（约 0.2 µs）。把测试断言从 `contains(&in_long_window)` 浮点逐位相等改为微秒级容差 `< 1e-4` 比较（断言目的仍是窗口保留语义），修正后连跑 **30 次 0 失败**。生产限流代码零改动。

### 7.4 实测不划算而主动回退、或明确留作后续的项（避免负优化与过度设计）

- **已主动回退 `estimate_tokens` 的 8 字节 ASCII 块循环**（[`context.rs`](../../crates/wxlink-assistant/src/context.rs)）：实现加测后发现，在仓库 `dev` 配置 `opt-level=1` 下，手写「逐字节取 `b[i]` 拼 `u64`」不会被合并成单条未对齐加载；纯 ASCII 200KB 长串吞吐虽从约 2360 MB/s 升到 3750 MB/s，但**中英混排 390KB 吞吐从约 1630 MB/s 掉到 951 MB/s（慢 42%）**——线上消息绝大多数是中文夹短标点/数字的短穿插，混排退化直接伤主路径。已将生产函数**逐字节恢复原样**（连同原注释一并还原，最终 `git diff` 该文件生产部分为 0 删除行、只在文件末尾纯新增测试），只保留新加的 10 万组随机 Unicode 边界 fuzz 对拍测试。
- **已主动回退 `is_readable` 单趟化**：单线程干净复测发现单趟混合循环约 **475 ns/次** 反而比原三趟简单循环 **422 ns/次** 慢约 11%（并行测量时的 1.00x 是竞争噪音）。同样已恢复生产原实现，仅保留新增的 5 万组参考对拍测试（覆盖前 2 字符 `\r` 拒绝与正文 `\r` 豁免的差异和 30% 阈值边界）。
- **未做 `flush_session` 提前读历史/规则前移**：那会改变异常分支与上下文诊断字段的产生时机；且本波 `RuleSet` 构建本身已快约 2.5~3 倍（单次约 30 µs），再去动 `flush_session` 时序的收益与风险不成比例。`engine.rs` 里一处提及「克隆衰减视图」的旧注释因不在白名单未改，不影响行为。
- **未上 UIA `CacheRequest` / `FindAll` 批量属性缓存**：微信 Qt 自定义 UIA 节点对缓存属性请求的兼容性仍需真机核对，延续前三波「未做真机验证不动底层调用链」的原则。
- **`context_builder` 可选 `clean_self_text_into` 流式清洗未做**：现有 batch 单次清洗（去掉重复清洗）已落地并通过 3,000 组全等对拍，再改流式清洗对收益增量有限而边界风险高，按「不过度打磨」原则保留。

### 7.5 lead 本波自己的失误与纠正记录（如实记录，不藏进流水账）

1. **我误用 Node 字符串切片把 `parse.rs` 尾部 173 行截断过**：在替换一处测试 `format!` 写法时，我先把子串 `after` 截成 `innerIdx + 1500` 窗口，再拿 `after.slice(...)` 拼回整串，导致窗口之后的文件内容被截掉（行数从 3308 掉到 3136）。发现 `rustfmt` 报未闭合定界符后，我从子代理 `p4-msg-decode` 的本地会话日志（`.jsonl.zstd` 解压）里找到它死前最后一次 `read` 工具结果（行号连续的 2945~3308 原文），以稳定锚点行逐行对齐拼回完整尾部，并通过独立 `rustfmt` 格式化解析与全包测试确认无残留缺失。教训：任何大文件修改不用窗口子串拼接，统一用完整串精确 `replace` 或 `tools.edit` 并立即跑解析校验。
2. **修孤儿 `.db` 竞态的第一版补丁把连接复用关坏了**：我在 `Snapshot::drop` 的 `if last` 里起初**无条件**执行了 `state.conns.remove(&self.path)`，结果正常缓存快照每跑完一批就关掉连接，跨批复用失效——被官方全量测试 `sql_batch_cached_conn_matches_ref_across_batches_and_invalidate`（断言 `state.conns.len() >= 2`）当场抓到，随即收窄到只在 `retired` 退役分支里执行（既保跨批复用又防孤儿文件），两个测试随后各连跑 20 次全过。
3. **我写的两个对比测试基准本身带干扰，自测后已清理**：一处在计时循环内每次 `format!` 新建字符串，把 `SenderMap` 哈希表开销淹没成 `0.89x` 假数据；另一处把输入 `clone` 放进了新旧不同侧导致口径不对等。已改成计时外预建字符串/输入再计时，复测 `SenderMap` 为真实的 `2.33x` 加速。
4. **平台 HTTP 503 故障中断与半成品收拢**：本波 11 个首批并行实现代理运行期间，上游模型服务爆发集中 HTTP 503，先后有 **8 个实现代理（含中途补派重撞 503 的 `p4-gui-chat-bubbles-b`）被打断退出**。我没有盲目继续批量重派（避免反复撞故障和制造半成品），而是保留仍在正常推进的存活代理跑完（6 个后续正常交卷，另有 3 个补位代理中 2 个正常交卷），对中断代理的文件逐个做 `rustfmt` 语法与 `git diff` 审计——发现多数代理死前已把代码和测试写全（如 `view/chat.rs`、`live_read.rs`、`uia`、`parse.rs`），少数只留下已写好参考函数但还没写 `#[test]` 的测试桩（如 `service.rs` 的 `// __P4_MORE_TESTS__` 标记与 `LegacyParseCache` 占位），这些缺口全部由 lead 直接读代码补齐并用真实编译/Clippy/测试验证收口，未删任何仍有价值的新测试。

### 7.6 第 4 波验证矩阵与 UI 截图自证

| 验证项 | 第 4 波最终结果（实测命令与退出码） |
|---|---|
| 静态门禁 `verify-wxlink.ps1 -Stage quick`（`fmt` + `check --workspace --all-targets` + 23 模块架构门禁 + 5 组 Clippy） | **全部 OK，`-D warnings` 零警告，`VERIFY_OVERALL_FAIL=0`** |
| 默认全量测试 `build.bat test --workspace --locked` | **退出码 0，62 套件 1774 通过 / 0 失败 / 28 忽略**（较第 3 波 1698 净增 **76** 个默认用例；较最初基线 1472 净增 **302** 个） |
| 离线测试矩阵 `test-offline`（8 组纯离线/无默认特性组合） | **8 组全部 OK**（cli 16、bot 37、engine-events 31、engine-bare 15、gui-offline 308、mcp-offline 58、message-offline 13、archive-default 24 通过，0 失败） |
| 官方完整离线 CI `pwsh -File ./ci.ps1 -Offline`（含 `--frozen`） | **退出码 0（「本地 CI 全部通过」）**；CI 内 **81 个测试套件行累计 2276 通过 / 0 失败 / 32 忽略**（较第 3 波 CI 2186 净增 **90** 个）；`doc_lint`、`doc_contract`、`cargo deny`（advisories/bans/licenses/sources ok）全过，`Cargo.lock` 0 行 diff |
| Windows PowerShell 5.1 实跑 `powershell -File ./ci.ps1 -Offline -LintOnly` | **退出码 0**（依赖边界 23 模块、格式检查、5 组 Clippy 全部通过） |
| 仓库自带纯内存基准 `perf_bench`（仅该文件 4 个用例，未跑任何真机 `--ignored`） | **4/4 通过**，三档上下文输出 `fp`（`0d7edade85884424`、`90a4db2f3468974d`、`dd9c37a6e119eadb`）与改前**逐位一致** |
| GUI UI 截图自证（只用 `target/debug/wxlink-gui.exe` 的 `screenshot` 特性 + demo 夹具；Live 非离线 demo 配不存在的 `WXLINK_TEST_PIPE` 隔离管道，绝不连线上 engine） | 3 张 PNG 均自动保存并正常退出（子进程 `exit 0`，无残留 GUI 进程），人工 `read_image` 逐张看图核查：① Live 聊天气泡+会话列表（`p4_live_bubbles.png`）气泡左右对齐、发送者名/时间、决策徽章完整无重叠；② Backup 选择器（`p4_backup_picker.png`）`show_rows` 勾选与右侧类型计数对齐、行高与自适应高度正常；③ 档案页（`p4_records_page.png`）布局与前波一致 |
| 线上进程与用户资产红线 | 5 个 `Weixin`（PID 3088、19660、29916、45480、48956）全部 `Responding=True` 且启动时间未变；线上 `wxlink-engine` PID 15520（02:58:40）与 `wxlink-gui` PID 23352（02:58:41）仍在跑原 release（`target/release` 未重链）；用户 `profiles/4.2.1.57.toml` 仅用户原 2 行改动（`2 insertions, 2 deletions`）；7 个 `.bak` 保留；`Cargo.lock` 0 行 diff；5 个含中文 `.ps1` UTF-8 BOM 均在（`doc_lint` BOM 门禁锁定）；`target/` 封板体积 **16.59 GiB**（C 盘可用 **239.1 GiB**，未再膨胀） |

**上线方式（与第 3 波相同）**：以上全部性能与安全改进都在工作区并已全量验证，但**线上运行的 engine/GUI 与微信内载荷仍是旧 release 二进制**。用户方便上线时：先执行 `wxlink engine stop` 优雅停机（让常驻泵还原 E8 并自卸），再执行 `cmd /c "build.bat build --release --workspace --locked"`，随后启动新版 engine 与 GUI 即可。