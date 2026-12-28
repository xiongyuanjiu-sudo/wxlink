# 实时只读链路

读取和写入是两条独立的路径。看会话、读消息、监控新消息和 MCP 查询走本地只读快照，不加载 `wxlink_payload.dll`，不需要版本 profile 或 RVA；只有发送消息才进入 payload 注入链路。

> 2026-12-24 增加了**显式实验开关**，不改变上面的默认路线：直连 CLI 可加 `--resident-payload`，或启动 engine 时设 `WXLINK_READ_BACKEND=resident_payload`，让实时读取改走常驻 payload（持续驻留复用；2026-12-24 起不再空闲 30 秒自动卸载，手动关闭或退出时卸载）。它要求先开常驻，默认、拼错、快照失败都不会自动改走它，也不会反向自动降级。**15 分钟实测仍偶发读取失败，后续重查询伴随微信崩溃，因此该实验默认关闭且不推荐启用，仅留作复现研究。** 后续给实验只读加了忙库有界等待、SEH 丢缓存后最多复核一次，并取消60秒周期重扫；合成测试通过。M19 又在一台已登录真实微信上用当前发布构建短时验证了正常路径：开关关闭拒绝、同模块暖读/会话/2秒watch、自动卸载、冷重注和显式退出；**忙库与SEH恢复分支没有被健康样本触发，仍只有合成证据，不能视为稳定或长期soak通过**。证据、状态字段和边界见 [常驻 payload 读取实验](RESIDENT-READ-EXPERIMENT.md)。下面描述的是默认零注入快照。

## 分流位置

分流在 `Service::call` 一处完成，其他模块继续使用原来的 `Service::sql`、`sql_batch`、`read_messages`、`discover_sessions` 和 `Watcher`，不需要各自判断是否注入。

| 操作 | 后端 | 是否注入 |
|---|---|---|
| `Op::Discover` | `LiveReadBackend` 枚举账号的 `db_storage` | 否 |
| `Op::Sql` / `Op::SqlBatch` | 在临时明文快照上执行只读 SQL | 否 |
| `Op::DumpTable` | 从临时明文快照按 rowid 分页 | 否 |
| `Op::Send` | 原 payload 路径，白名单、限流、版本护栏保持不变 | 是 |

`Service::read_mode()` 返回 `readonly_snapshot`。engine 的 `status` 和 MCP `wx_status` 新增：

```json
{ "read": { "mode": "readonly_snapshot", "injects": false, "stats": null } }
```

原 `payload` / `injector` 字段仍表示写入依赖（以及显式实验读取），不能单靠它们判断默认读取是否可用。显式实验时 `read` 会变成 `mode=payload_resident_experimental`、`injects=true`、`stats` 为当前 engine 进程的计数对象；以 status 实际字段为准。

## 一次读取做什么

1. 读取当前账号的 SQLCipher 数据库目录。默认从 `Documents\xwechat_files\*\db_storage`（兼容 OneDrive）选数据库总量最大的账号目录。
2. 对本次查询涉及的每个库，比较主库和 `-wal` 的大小与纳秒修改时间。指纹未变且明文仍在，直接复用。
3. 如果只是 WAL 增长、主库指纹没变，先尝试增量回放：只复制 WAL，核对已提交前缀的盐、长度、SHA-256 摘要，只为新增的已提交帧做 HMAC 校验和解密。没有查询借用旧快照时直接原地写回缓存文件；有查询正在读时写到一份新副本，旧文件等借用释放后再删除。详见下文“WAL 增量回放”。
4. 不满足增量条件或增量校验失败时，回退到整库重建：把主库和 WAL 复制到 `%TEMP%\wxlink-read-<pid>-<时间>-<序号>`。复制前后再次比较指纹；不一致就丢弃重试，仍不稳定则报错，不发布半份副本。
5. 整库重建时在密钥缓存中按文件头 salt 查找，并用复制出来的第 1 页做 HMAC-SHA512 校验。缓存未命中时只做 `PROCESS_VM_READ`，调用 `keyfind::find_keys_via_salt` 一次扫描多个库；新密钥写回 keyring，写失败不影响本次已验证结果。
6. 逐页校验 HMAC 后解密到同一临时目录，同时合并已提交的 WAL 帧。临时明文库通过 `immutable=1` 只读 URI 打开，不再创建 `-wal` / `-shm`。
7. 用 rusqlite 执行原 SQL，返回形状与 payload 保持一致。通用 SQL 仍限制 500 行、只允许 SELECT/WITH，并经过 `sqlguard`；`SessionTable` 家族仍被永久拒绝。`DumpTable` 每批最多 5000 行，并继续提供类型标记供导出无损还原。
8. 后端析构时递归删除临时明文目录。只要 engine 或 CLI 进程正常退出，快照就不会留在磁盘。

这是文件级拷贝加页面校验，不是卷影复制（VSS）。指纹检查、最多三次重试和逐页 HMAC 能挡住常见的中途写入与损坏；不承诺在微信高速写入时得到某个指定事务时刻的数据库。失败时本轮查询报错，监控下一轮重试。

## WAL 增量回放

SQLCipher 4 每个 WAL 帧都带页号、提交页数和独立 HMAC。主库不变时，新消息的提交只会在 WAL 尾部追加帧，不需要重新解密主库的几十万页。

缓存里的每个库保存已应用 WAL 的状态：`salt1`/`salt2`、已提交帧数、前缀字节数，以及“WAL 文件头 + 这些帧”的 SHA-256。下次只看到 WAL 变化时：

1. 稳定复制 WAL 到本次暂存目录，确认复制期间主库没变；不复制主库。
2. 从末尾向前核对：WAL 头 salt 必须和缓存状态一致，文件不能比已应用前缀短，`[0..已应用字节数]` 的 SHA-256 必须相同。这挡住 WAL reset、checkpoint 后重写、同盐伪造或旧帧被改写。
3. 从已提交帧数之后扫描到最后一个完整提交帧，包含此前未提交、现在已提交的尾帧。每帧先用缓存密钥解密并通过 HMAC-SHA512；只在最后一个提交帧执行页数截断，未提交尾帧永远不写。
4. 全部新帧校验通过后才落盘。没有查询借用该库的明文快照时，先备份将被覆盖的旧页，再原地写回；写到一半失败就恢复旧页和旧长度。回滚也失败时丢弃缓存项和文件，下一次强制整库重建。
5. 有查询正在读旧快照，或新提交会缩短数据库时，不原地改：复制旧明文到新一代文件，写增量并成功后再发布。旧一代由引用计数保护，等最后一个读者释放后删除。

整库重建的返回值同样记录本次已合并的 WAL 前缀。因此引擎从冷启动转入热读取后，第一条新消息起就能走增量，不需要先跑一次“建立基线”的额外命令。

以下情况不做增量，直接整库重建：主库大小或 mtime 变化（checkpoint、整库替换）、WAL 消失或变短、WAL 头 salt 变化、已应用前缀摘要不一致、增量 HMAC 失败、索引或解析异常。主库与 WAL 的复制和指纹规则与原来一致，没有跳过 HMAC 或接受未提交事务。

## 监控与新鲜度

`Watcher` 的 WAL 预筛现在同时比较主库和 WAL 的大小、修改时间，能发现 checkpoint 和整库替换；以前只看 WAL，主库变化可能漏掉。

无变化时只做文件元数据比较，不读库、不解密、不扫内存。目标库变化后：

- 只重建发生变化且被本次查询用到的库；
- 同一引擎进程里，会话列表、`wx_read` 和监视线程共用一份只读后端（`Engine::read_service`）；
- 重复读取已验证的快照直接复用，不再扫微信内存；
- 新消息只让 WAL 增长、主库未 checkpoint 时走增量回放，只解密新提交的帧；WAL 刚重置或刚 checkpoint 时退化为整库重建。短时间多笔提交可合并到一次刷新，刷新后查询仍是原来的 SQL。

冷缓存下一次查询多个库时，`SqlBatch` 只准备每个库一次，并把缺失密钥合并成一次内存扫描。没有缓存过密钥、且对应库从没被当前微信进程打开的库会明确报“无法为只读快照取得密钥”，不会退回注入或伪造空密钥。

## 扩展库快照直连读取（通讯录/好友、朋友圈、收藏、群成员）

除通用 `Op::Sql` / `SqlBatch` / `DumpTable` 外，`wxlink-core` 还提供对象安全的快照连接回调通道：

- `ReadBackend::with_plain_dbs(dbs, f)`：默认实现直接报错且不执行回调（常驻 payload 等不支持的后端不受影响）。`LiveReadBackend` 实现先用 `ensure_dbs` 一次准备并 pin 住全部目标快照（任一失败立即释放已拿 pin，绝不只拿半个库集去回调），在持有任何连接锁之前取齐缓存连接 `Arc`，再按 Mutex 指针地址排序且对重复库连接只加锁一次，最后按输入 `dbs` 原顺序映射成 `&Connection` 切片调用回调。所有连接保持 `query_only=ON`；回调期间持有 pin 与 guard，不持 `state` 锁，析构顺序保证先放连接锁再释放 pin。
- `Service::with_snapshot_dbs(dbs, f)`：固定调用 `self.snapshot_read`（非 `current_backend()`），因此**即使用户把读取模式切到实验性 `resident_payload`，这些查询也固定走零注入快照**。外层 `Err(WxError)` 只表示快照准备/后端失败；回调自己的业务错误 `E` 原样放在内层返回，不经字符串反推错误码；`T`/`E` 不借用连接引用，编译期杜绝快照内部引用逃逸出 pin 生命周期。

engine 的 `contacts` / `moments` / `favorites` / `group_members` 四个协议 op（MCP 工具 `wx_contacts` / `wx_moments` / `wx_favorites` / `wx_group_members`）复用这一通道，直接调用 `wxlink-vault` 基于 `&rusqlite::Connection` 的参数化只读查询，与离线 `wx_vault_*` 共享同一套解析、脱敏和过滤代码，但数据源是 engine 管理的实时零注入快照（复用快照缓存和 WAL 增量回放，不需要先跑 `dbbackup`），且不受通用 `Op::Sql` 500 行硬上限截断影响。

收藏查询优先同批钉住 `favorite.db` + `contact.db` 还原发送人/会话显示名；若 `contact.db` 因未打开缺密钥导致准备失败，自动降级只读 `favorite.db` 并在返回中标 `contacts_available=false`（显示名退回 wxid），不把联系人附属库故障放大成收藏不可用。

## 为什么这样做

- 读命令不再依赖 RVA、payload DLL 和注入器产物。只看消息、接 MCP 查询或盯新消息的进程可以完全不加载 DLL。
- 写入路径保持原样：白名单、限流、版本护栏、SEH 和只读导出语义都没有因这次改动放宽。
- 在公共 `Service` 层分流，CLI、直接 bot、engine、GUI 经 engine、MCP 经 engine 都得到同一行为，避免各写一份“只读适配”后分叉。
- 独立后端可用 `Service::with_read_backend` 注入替身和合成数据，测试不需要真实微信或注入器。

## 合成验证覆盖

`crates/wxlink-core/src/live_read.rs` 内有合成 SQLCipher 4 库夹具，把普通 SQLite 明文按真实页大小、80 字节保留区和 HMAC 布局加密后测试：

- `reads_messages_without_payload_or_injector`：payload 和注入器路径都不存在时仍能读消息。
- `discovers_sessions_through_dump_and_batch_without_payload`：会话反查走 `DumpTable` 与 `SqlBatch` 的只读路线。
- `refresh_rebuilds_snapshot_after_source_changes`：源库替换后能看到新消息。
- `sqlcipher4_wal_incremental_matches_full_decrypt_and_rejects_resets`：用合成加密帧验证增量结果和整库重解逐字节一致；未提交尾帧不生效；WAL 变短、salt 变化、旧前缀被改或新帧密文被改时拒绝增量，校验失败不改目标明文。
- `incremental_wal_refresh_matches_full_decrypt_and_falls_back_on_reset`：用真实 SQLite 在 WAL 模式连续提交生成帧，再加密成 SQLCipher 夹具。主库字节不变时只回放新增帧并读到新消息；无借用时原地写回，借用中发布到新副本且旧字节不变；WAL 回退时自动整库重建。
- `monitor_delivers_new_message_without_payload`：`Watcher` 的预筛、拉取与解析在源库变化后交付新消息。
- `snapshot_temp_directory_is_removed_on_drop`：最后一个服务释放后临时明文目录被删除。
- `refresh_keeps_an_in_flight_snapshot_until_the_reader_finishes`：刷新时旧快照仍被查询借用就不会被删除，最后一个借用释放后才回收。
- `missing_keys_do_not_fall_back_to_injection`：缺密钥时返回明确错误。

## 实机验证与边界

2026-12-24 在本机 4.2.1.57 上做过只读冒烟：读取、会话列表、引擎监控启停和 MCP `wx_read` 均成功，运行前后 5 个 `Weixin` 进程全是 `Responding=True`，各 `Weixin` 进程没有加载 `wxlink_payload.dll`，CLI 退出后 `%TEMP%\wxlink-read-*` 无残留。过程没有发送消息、没有注入、没有保留个人明文。

上一轮只读解耦发布版实测：常驻 engine 首次 `read`（冷缓存）墙钟 4.95s，第二次 251ms
（都含 ctl 客户端启动）；`sessions --limit 3 --refresh` 内部耗时 588ms
（墙钟 743ms，646 张表）；`status` 墙钟在此前同版本发布构建上为 92ms。冷缓存
要复制并解密整库：单次 CLI `read ... 5` 墙钟 4.47s，`sessions 1` 墙钟 5.89s
（内部 5.5s）。

WAL 增量回放用发布配置和合成大库实测（主库 184,393,728 字节，约 176 MiB，新提交一帧后 WAL 为 4,152 字节；再提交一帧后为 8,272 字节）：

| 操作 | 耗时 |
|---|---:|
| 整库刷新（复制 + 全量 HMAC/AES 解密 + WAL） | 745ms |
| 无借用时原地增量刷新 | 13.8ms |
| 有借用时复制旧明文并增量发布 | 55.4ms |
| 整库刷新后读最近 30 条消息 | 263.7ms |
| 增量刷新后读最近 30 条消息 | 274.9ms |

增量把刷新本身降了约 54 倍，但查询最近 N 条仍要扫该消息分库（没有 create_time 索引），所以总延迟会从约 0.2～0.3 秒的查询时间起步。复现命令：`build.bat test -p wxlink-core --release bench_incremental_refresh_on_large_database --locked -- --ignored --nocapture`。这是合成基准，不是微信真机的 WAL 增长实测。

增量版最终发布版也再次做了真机只读冒烟：CLI `sessions 1` 墙钟 6.97s（内部 6.6s）、`read ... 5` 5.09s；常驻 engine 三次 `read` 分别 4.97s、353ms、251ms（均含 ctl 启动），`status.read` 为 `readonly_snapshot` / `injects=false`。运行期间观察的 `message_*.db-wal` 没有新写入，因此这次实机没有自然触发增量分支；上述真机数字只证明整库读取与热复用仍正常，增量正确性和性能证据来自合成 SQLite WAL 夹具与基准。

- 只读后端目前只验证标准 SQLCipher 4 参数（page_size 4096 / reserve 80 / KDF 迭代 256000）。其它参数或未来微信版本需要先扩充参数探测。
- 未打开的库如果有可用缓存密钥，也能从磁盘快照读取；没有缓存密钥时仍无解，需要先在微信打开该库取一次密钥。
- 默认只选一个账号目录，多账号同时读取尚未提供参数。
- 进程被强杀或启动失败时析构不会运行，可能留下 `%TEMP%\wxlink-read-*` 明文目录。此时应退出使用它的进程并手动删除这些目录；正常退出由析构清理。
- 发送、草稿审批和旧 `export_*` 导出仍走 payload；本次没有把写链路或无密钥的完整导出迁移到只读后端。
