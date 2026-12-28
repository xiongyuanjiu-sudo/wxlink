# 弹窗只是症状，服务已经死了

> 症状：屏幕上不停冒 `inject.exe - Application Error 应用程序无法正常启动(0xc0000142)`。
> 修复：2026-11-12。**四个**独立缺陷叠加，见 PROJECT-STATE 第 19 节。

## 一眼看上去是什么

一个控制台程序（`inject.exe`）启动失败了，Windows 给它弹了个错误框。

最直接的反应是「把它关掉」「别弹了」。这个反应**没错，但是不够** ——
关掉弹窗只是把症状消掉了，底下有**四层**问题，每一层单独都会让服务停摆。

## 真正发生了什么

先从事件日志把时间线还原出来：

| 时间 | 事件 |
|---|---|
| 23:52:34 | payload 日志最后一次写入 |
| 23:53:32 | 第 1 个弹窗 |
| 23:53~00:03 | 20 次注入、20 个弹窗、**0 个响应** |
| 00:03:22 | engine 自己崩溃（`0xc0000409`）|
| 之后 | 没人拉起 engine，服务彻底停摆 |

**关键证据**：`%TEMP%` 里 20 个 `wxlink-req-*.json` 的时间戳和 20 个弹窗
逐个秒不差，而 `wxlink-resp-*.json` 数量是 **0**。

这说明：**每一次注入都失败了**。弹窗不是「偶发的小毛病」，
它是「每一次调用都在失败」的外在表现。

## 四层问题

### 第一层：失败不留痕迹

```rust
// 错的
return Err(WxError::InjectFailed(
    String::from_utf8_lossy(&raw).trim().to_string(),
));
```

`inject.exe` 启动失败时 stdout/stderr **全是空的**，所以错误信息是
**空字符串**。日志里只有一行「注入失败:」。

→ 修法：没有输出时，把退出码、注入器路径、pid、DLL 路径，
以及「这通常是什么原因」全写进去。让人能直接复制粘贴去手工复现。

### 第二层：错误框会卡住调用方

`inject.exe` 是 **CUI 子系统**（`subsystem=3`）。控制台程序启动失败时，
Windows 弹的是**模态**框 —— 进程要等人点「确定」才退出。

而宿主这边的 `Command::output()` 等的是**进程退出**。于是：

```text
注入失败 → 弹窗（等人点）→ 进程不退出 → output() 卡住 → 超时
```

**这个循环每 2 秒来一次**（bot 是 live 模式），10 分钟就堆了 20 个弹窗。

→ 修法：`CREATE_NO_WINDOW`。错误框属于控制台子系统，没有控制台就没地方弹。
再加一道 30 秒硬超时 —— 万一还是卡住，直接 kill，绝不让一次注入拖住整个 engine。

### 第三层：崩了就再也回不来

`Cargo.toml` 里 `panic = "abort"`。这意味着**一次 panic 不是退一层栈，
是 `__fastfail` 直接干掉整个进程**。

而 engine 里有两处写在**主线程**上的 `expect`：

| 位置 | 什么时候炸 |
|---|---|
| `main.rs:407` `.expect("spawn client thread")` | 建连接线程失败（句柄/内存紧张）|
| `engine.rs:319` `.expect("刚扫描过或已缓存")` | 缓存意外失效 |

任一处触发 = 整个 engine 消失。

而 GUI 的 `launch_budget` 是 `u8 = 1`：**只在启动时允许拉一次**。
engine 崩了不会重拉。用户看到的是「界面还亮着、显示已连接，但什么都不动」。

→ 修法：`expect` 改返回错误；`launch_budget` 改成 20 次 + 退避
（首次立刻、之后 5s/15s/60s 封顶）+ `crash_streak` 计数。

### 第四层：恢复只是「进程起来了」，不是「服务回来了」

修完前三条，engine 能被 GUI 自动拉起来了。但拉回来的是**干净进程**：
bot 没跑、监控没跑。

于是服务进入最迷惑的形态：

```text
engine 0.1.0   已连接      ← 绿点
微信运行中      1.1 GB     ← 绿点
注入就绪                   ← 绿点
限流生效                   ← 绿点
bot 运行中      live       ← 绿点
```

**全部是绿的，就是一条消息都不回。**

→ 修法：engine 启动时按**配置里的 targets** 自动恢复 bot；
live 开关落盘（`%TEMP%\wxlink-bot-runtime.json`）精确恢复。

**为什么 live 必须落盘**：一开始写成「一律恢复成 dry-run」，听起来是安全默认。
但那会让 bot「显示运行中、计数器在涨、一条都不真发」——
静默死亡换了个位置重现。

**为什么按配置恢复而不是「上次状态」**：用户手动停了 bot，
重启后它自己又开了，是违背意图的。配置里的 targets 才是用户明确表达过的意图。

## 教训

### 1. 弹窗数量 = 失败次数，先数一数

看到满屏弹窗，第一反应是「关掉它」。但**弹窗的数量本身就是信息**：
20 个弹窗 = 20 次失败。去 `%TEMP%` 一比对，立刻就知道是「每次注入都挂了」
而不是「偶尔弹一个」。

**如果当时只是关掉弹窗，这个问题会以「bot 突然不回复了」的形式再次出现，
而且更难查** —— 因为那时候没有任何可见症状了。

### 2. `panic = "abort"` 把 `expect` 变成了核弹

在 `panic = "unwind"` 的默认配置下，线程里 panic 只死一个线程，主线程还能继续。
`abort` 之后，**任何位置的 `expect` 都是全局致命** —— 包括那些写在
「逻辑上不可能失败」的地方的 `expect`。

这个项目的 `Cargo.toml` 里明确写着 `panic = "abort"`（为了省体积，
注入速度由 DLL 大小决定）。所以规则是：

> **在 engine / GUI / bot 的主线程路径上，不许出现 `expect` 和 `unwrap`。**
> 只有测试代码可以。

### 3. 「进程起来了」不等于「服务回来了」

这是这次最反直觉的一条。

自动拉起 engine 之后，界面**每一个指标都是绿的**：engine 已连接、
微信运行中、注入就绪、限流生效、bot 运行中。用户会认为一切正常。

可以下结论：**当自动恢复做完之后，「状态栏全绿但没反应」是最难查的形态**，
比崩溃更难 —— 崩溃至少有个红点。

所以自动恢复必须恢复到**行为**（那条消息会被回复），
不只是**进程**（engine 在跑）和**状态字段**（界面显示已连接）。

### 4. 「不弹窗」和「能恢复」是两件事

`CREATE_NO_WINDOW` 只是让失败**不再打扰用户**。它不解决：
- 注入为什么失败（没查清，怀疑杀软/资源紧张）
- 失败了怎么自愈（超时 + 错误信息 + engine 继续活着）
- engine 崩了怎么回来（GUI 自动重拉）

**只做第一条的话，问题从「满屏弹窗」变成「静默失败」，反而更糟。**

### 5. 改了默认行为，就要主动去找会打脸的测试

加完「engine 启动自动恢复 bot」之后，`engine_live.rs`（原 `contract.rs`）里两条测试立刻变红：

```text
bot_set_roundtrip
  assertion failed: 默认必须是 dry-run

bot_status_shape_is_stable_whether_running_or_not
  assertion failed: 默认应当是没在跑
```

第一反应容易是「测试写死了旧行为，改测试」。
但**测试没错**：它守的是「测试环境初始状态可控」。是我改的默认行为更宽了。

正确修法是让 **测试环境不触发新行为**，而不是放宽测试。
用 `WXLINK_TEST_PIPE`（本来就是测试专用隔离开关）作判据。

**判断标准**：新行为是给人用的，还是给测试用的？
如果是给人用的，测试就该看到它；
如果是「生产环境才需要」的，测试环境就该被挡住。

## 怎么预防复发

| 层 | 防线 | 测试 |
|---|---|---|
| 常量 | `CREATE_NO_WINDOW` 值必须对 | `create_no_window_flag_has_the_documented_value` |
| 错误信息 | 绝不能是空串 | `empty_injector_output_still_produces_a_readable_error` |
| 错误信息 | 注入器自己的报错优先 | `injector_own_message_is_preserved` |
| 恢复 | 预算必须 > 1 | `engine_crash_gets_relaunched` |
| 恢复 | 首次立刻、之后退避、封顶 60s | `first_relaunch_is_immediate_then_backs_off` |
| 恢复完整 | live 落盘后能读回 | `live_flag_survives_a_restart` |
| 恢复完整 | 坏数据回落 dry-run | `missing_or_broken_live_state_defaults_to_dry_run` |
| 恢复完整 | 没配 targets 不擅自启动 | `auto_restore_skips_when_no_targets_configured` |

## 相关

- [PROJECT-STATE 第 19 节](../../PROJECT-STATE.md)
- [watch-state-not-thread](watch-state-not-thread.md) —— 同样是「报成功但没做事」
- [试错记录索引](../LESSONS.md) —— 同类：「失败了但界面看起来正常」的案例都收在这里
- [AGENTS 安全红线](../../AGENTS.md)
