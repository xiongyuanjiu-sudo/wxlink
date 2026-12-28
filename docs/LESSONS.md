# 试错记录（索引）

> 这份文档记录**做错过的方向**和**踩过的坑**。
> 目的不是自我批评，而是避免重复：下次再想到同一个方案时，能先看到它为什么不行。
>
> **每条案例单独一篇，放在 [lessons/](lessons/) 下，共 27 篇。**
> 不要一次读完 —— 先按下面的表找到相关的那一条，只读那一篇。

## 按症状查

遇到问题先在这里找。左边是你看到的现象，右边是能解释它的案例。

| 症状 | 去看 |
|---|---|
| GUI 收发消息丢帧、连接莫名断开 | [命名管道 try_clone](lessons/pipe-try-clone.md) |
| 客户端拿到的字段和文档对不上 | [协议文档与实现分叉](lessons/protocol-doc-drift.md) |
| 程序能找到配置，换个目录就找不到 | [配置路径假设了工作目录](lessons/config-path-assumption.md) |
| 改代码没生效、行为还是旧的 | [payload DLL 陈旧](lessons/stale-payload-dll.md) |
| engine 连上了但第一个请求永远没响应 | [主循环里直接 accept](lessons/accept-blocks-mainloop.md) |
| **监控显示在跑，但一条消息都收不到** | [监控只改状态不启线程](lessons/watch-state-not-thread.md) |
| 改完配置服务像卡住、日志刷屏 | [热重载把「永远为真」写成条件](lessons/hotreload-always-true.md) |
| 测试进程挂死、跑 60 秒不返回 | [测试自己把自己锁死](lessons/self-deadlocking-test.md) |
| 清理逻辑在短命进程里从来不触发 | [进程内计数器节流](lessons/throttle-on-short-process.md) |
| TEMP 目录越积越多 | [临时文件 TTL 不够](lessons/temp-file-ttl.md) |
| **群消息发送者显示成错误的人** | [全局表 vs 分库表](lessons/global-vs-shard-table.md) |
| 托盘图标资源正确但系统不显示 | [托盘图标二进制格式](lessons/tray-icon-binary-format.md) |
| **托盘图标看得见，但左键右键都没反应** | [托盘指针没挂到窗口上](lessons/tray-clicks-dead.md) |
| 截图内容和实际界面不一致 | [截图抓的是滞后缓冲](lessons/screenshot-stale-buffer.md) |
| **状态栏突然全红、界面像坏了** | [一个浮点数毁掉整个状态栏](lessons/float-breaks-status.md) |
| **同一条消息显示两次**（修好后会复发，见该篇「第二次复发」） | [乐观回显重复](lessons/optimistic-echo-duplicate.md) |
| **开了自动回复却不回复** | [三步都正确功能仍不可用](lessons/bot-no-input-source.md) |
| 命令行开关设了却不生效 | [`--live=false` 被解析成字符串](lessons/cli-bool-as-string.md) |
| **配了 LLM 却一直在发兜底回复** | [LLM 引用了没设置的环境变量](lessons/llm-key-not-set.md) |
| 上下文偶发超长、模型回复变差、请求失败 | [按条数控制上下文，不是按长度](lessons/context-by-count-not-length.md) |
| 契约测试全部挂掉、报「等锁超过 180 秒」 | [测试锁文件的残留阈值](lessons/self-deadlocking-test.md) |
| 临时目录里的 DLL 副本越堆越多 | [按大小控制还是按数量控制](lessons/dll-cache-size-vs-count.md) |
| **长期存在的临时文件跑了十分钟就消失、功能"时好时坏"** | [TEMP 控制文件被清理逻辑删掉](lessons/temp-control-file-deleted.md) |
| **校验/闸门类功能一上线就把正常业务全挡住** | [测试数据的「时间属性」不对](lessons/test-data-needs-time-dimension.md) |
| **换了人设，回复还在用旧名字** | [人设打不过历史](lessons/history-poisons-identity.md) |
| **回复开头多一个「我：」**（群聊，还会累积成「我：我：」）| [人设打不过历史](lessons/history-poisons-identity.md) 的第二段 |
| **以为有两个人在问，实际只有一个人**（复述"你俩"）| [人设打不过历史](lessons/history-poisons-identity.md) 的第三段 |
| `--test-llm` 正常但线上表现不对 | [人设打不过历史](lessons/history-poisons-identity.md) —— 验证路径不一致 |
| **消息内容显示成 `(�/� …` 这种乱码** | [长文本是 zstd 压缩的](lessons/text-may-be-zstd.md) |
| **bot 发出去的回复带乱码** | [长文本是 zstd 压缩的](lessons/text-may-be-zstd.md) —— 自我强化循环 |
| **屏幕上不停弹 `inject.exe - Application Error`** | [弹窗只是症状，服务已经死了](lessons/popup-is-symptom-not-cause.md) |
| **界面显示已连接，但 bot 和监控全停了** | [弹窗只是症状，服务已经死了](lessons/popup-is-symptom-not-cause.md) —— engine 崩了没人拉 |
| **程序突然消失，日志里只有一个退出码** | [崩了，但现场是空的](lessons/crash-with-no-traces.md) |
| **崩溃报告写了，但不知道 hook 有没有生效** | [崩了，但现场是空的](lessons/crash-with-no-traces.md) —— abort 下 hook 仍会跑 |

## 按主题分

**安全类**（做错了会让微信崩溃或发错消息）

- [全局表 vs 分库表](lessons/global-vs-shard-table.md) —— 会把发送者认成别人
- [浮点数毁掉整个状态栏](lessons/float-breaks-status.md) —— 一个字段毁掉整块状态
- [乐观回显重复](lessons/optimistic-echo-duplicate.md) —— 用户以为发了两次
- [三步都正确功能仍不可用](lessons/bot-no-input-source.md) —— 开了却不工作
- [LLM 引用了没设置的环境变量](lessons/llm-key-not-set.md) —— 配了却不生效
- [人设打不过历史](lessons/history-poisons-identity.md) —— 模型模仿自己的旧发言；
  另有「同一条消息在 prompt 里出现两次」一段

**协议与接口**

- [命名管道 try_clone](lessons/pipe-try-clone.md)
- [协议文档与实现分叉](lessons/protocol-doc-drift.md)
- [主循环里直接 accept](lessons/accept-blocks-mainloop.md)
- [CLI 布尔参数](lessons/cli-bool-as-string.md)

**生命周期与资源**

- [配置路径假设了工作目录](lessons/config-path-assumption.md)
- [payload DLL 陈旧](lessons/stale-payload-dll.md)
- [监控只改状态不启线程](lessons/watch-state-not-thread.md)
- [热重载永远为真](lessons/hotreload-always-true.md)
- [进程内计数器节流](lessons/throttle-on-short-process.md)
- [临时文件 TTL](lessons/temp-file-ttl.md)
- [按条数控制上下文](lessons/context-by-count-not-length.md)
- [按大小 vs 按数量控制](lessons/dll-cache-size-vs-count.md)
- [TEMP 控制文件被清理逻辑删掉](lessons/temp-control-file-deleted.md) —— 第四次踩同一个坑
- [弹窗只是症状，服务已经死了](lessons/popup-is-symptom-not-cause.md) —— 失败/恢复/自愈是三层
- [崩了，但现场是空的](lessons/crash-with-no-traces.md) —— 崩溃留痕三层修法

**验证方法**

- [测试数据的「时间属性」不对，测试会给出假绿](lessons/test-data-needs-time-dimension.md)
  —— 校验类功能必须用真实数据分布验一遍

**平台细节**

- [托盘图标二进制格式](lessons/tray-icon-binary-format.md)
- [托盘指针没挂到窗口上](lessons/tray-clicks-dead.md) —— 能看见但点不动
- [截图抓的是滞后缓冲](lessons/screenshot-stale-buffer.md)
- [测试自己把自己锁死](lessons/self-deadlocking-test.md)

## 贯穿性结论

翻完这些案例，真正反复出现的只有几条：

**1. 「报告成功」不等于「真的做了」**

监控只改状态不启线程、CLI 参数被静默丢弃、热重载以为 targets 变了 ——
三个案例指向同一件事：**有副作用的 API，返回值必须来自副作用真的发生之后。**

**2. 一个字段的形状错误，能毁掉整块数据**

浮点数毁状态栏：`StatusData` 整体解析，一个字段失败全部报废。
协议边界上的数值字段必须宽容，或者两侧都严格。

**3. 注释写了「之后会处理」，就要去确认那个处理真的存在**

乐观回显案例里，注释说「等 engine 回读时被替换」，
读起来完全正确 —— 但替换的代码从来没写。

**4. 用成本单位设限，不要用数量单位**

上下文按「条数」限制，被一条长消息打穿（[案例](lessons/context-by-count-not-length.md)）。
临时文件按「平均速率」设计容量，被峰值打穿（[案例](lessons/temp-file-ttl.md)）。
两次都是**用错了单位**，而不是算错了数。

**5. 用户报的是症状，不是根因**

用户说「好像是我没切 live」时，如果只验证这一条，
那个让提示消失的渲染 bug 会一直留着。

**6. 验证路径不一致，等于没验证**

`--test-llm` 输出正常就宣布「人设生效」，但那条路径**不带历史**，
而线上是带的（[案例](lessons/history-poisons-identity.md)）。
同一个功能的「快速验证入口」如果和线上走的路径不同，
它验出来的结论就不能直接套到线上。

**7. 失败之后的三件事，缺一件就是「静默死亡」**

弹窗那次事故把失败处理拆成了三层，每一层单独都可能让服务停摆：

| 层 | 问题 | 不做的后果 |
|---|---|---|
| 失败要留痕 | 错误信息是空字符串 | 排查只能靠猜 |
| 失败要能控 | 错误框卡住调用方 | 一次失败拖死整个 engine |
| 崩了要能回 | GUI 只允许拉一次 engine | 服务永久停摆，界面还显示"已连接" |

**只做第一层（把弹窗关掉），问题会从「满屏弹窗」变成「静默失败」，反而更糟。**

**8. 「能自愈」和「知道为什么坏」是两件事**

弹窗事故 + 崩溃留痕合起来是三层：

| 层 | 问题 | 不做会怎样 |
|---|---|---|
| 崩了要能回 | engine 死了没人拉 | 服务永久停摆 |
| 回来了要能干活 | bot 没恢复 | 界面全绿但一条不回 |
| 坏了要知道为什么 | 没有调用栈 | 下次崩你还是不知道为什么 |

**只修前两层，服务能自动回来，但每次崩都是一次盲案。**

**9. 干净的命名空间要共享「哪些是有用的」这份知识**

`cleanup_old` 负责清理 `%TEMP%` 里 `wxlink-` 开头的文件，
而各种控制文件（日志、句柄缓存、表清单、常驻开关）也往那里写。
两套逻辑用同一个命名空间，却没有共享"哪些不能删"这份知识 ——
**这个项目已经因此踩了四次**，最后一次是常驻开关被删，
导致常驻跑十分钟后悄悄失效（[案例](lessons/temp-control-file-deleted.md)）。

**10. 测试数据的分布要覆盖判据的边界，不只是"能触发"**

WAL 压力闸门用「文件大小」判"正在写"，单测造了个 4MB 文件断言判 Hot ——
全绿。实机上 `contact.db` 的 WAL 也是 4MB，但它 **49 分钟没动过**。
判据选错了，而测试恰好对此不敏感（[案例](lessons/test-data-needs-time-dimension.md)）。

校验类功能（闸门 / 限流 / 熔断）必须用**真实数据分布**验一遍，
因为造出来的数据总是偏"干净"，而真实系统里最危险的是那些
**看起来极端、实际是稳态**的情况。

---

**新增案例的格式**：在 `lessons/` 下建一篇，
包含「当时的想法 / 实际结果 / 根因 / 修法 / 教训」，
然后在本文件两张表里各加一行。
