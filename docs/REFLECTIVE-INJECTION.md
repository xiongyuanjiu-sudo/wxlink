# 反射加载注入后端（显式 opt-in）

> 状态：已实现，默认关闭。默认注入仍是 `CreateRemoteThread + LoadLibraryW`；
> 只有显式选择反射模式才改走反射加载：在 `bot-config.toml` 顶层写
> `inject_mode = "reflective"`（GUI 配置编辑器的「常驻注入」卡片可切换），
> 或设置环境变量 `WXLINK_INJECT_MODE=reflective`（优先级更高，调试/覆盖用）。
> 反射加载只改变「模块以什么方式进入微信进程」，不改变任何安全红线：
> 仍然是零 hook、SEH 包裹所有微信内部调用、payload 只写 `%TEMP%\wxlink-*`。

## 为什么需要它

`LoadLibrary` 注入后，`wxlink_payload_<sha>.dll` 会出现在 PEB 的三条模块链表和
`CreateToolhelp32Snapshot` 的模块表里（`wxlink modules` 一眼能看到）。反射加载
（`inject.exe --reflective`）把 DLL 手工映射进目标进程的私有内存，不经过加载器，
因此进程里**没有模块记录**，内存里也看不到 `wxlink_payload_*.dll` 路径特征。

代价是 payload 失去了加载器提供的三样东西，必须自己补：

| 正常加载 | 反射加载下的缺失 | 本实现怎么补 |
|---|---|---|
| 模块在 PEB 模块表里，`GetModuleFileNameW(hinst)` 可用 | 模块不在表里，拿不到自身路径 | `self_module_dir()` 返回 `None`，由宿主下发的 `profiles_dir` 兜底 |
| 加载器分配静态 TLS 索引并初始化每线程 TLS 块 | Rust std / CRT 的 `_tls_index` 指向不存在的槽位 | 见下节「TLS 适配」 |
| `FreeLibraryAndExitThread` 卸载自己 | 模块不是 LoadLibrary 装的，不能调它 | 见下节「卸载」 |

## 怎么显式启用

两种方式，优先级：环境变量 `WXLINK_INJECT_MODE` > 配置文件 `inject_mode` > 默认 standard。

### 方式一：配置项 `inject_mode`（推荐，落盘、可热重载）

在 `bot-config.toml` 顶层（第一个 `[段]` 之前）写：

```toml
inject_mode = "reflective"   # "standard"（默认 LoadLibrary）| "reflective"（反射手工映射）
```

- GUI：配置编辑器 →「基础与白名单」→「常驻注入」卡片里的「注入方式」分段按钮
  （标准加载 / 反射加载），保存后写回顶层 `inject_mode`。
- engine 启动时读取并写入 core；配置热重载 / GUI 保存时也会重新读取。若值变了，
  `apply_resident` 会先卸载旧的常驻实例（不论标准还是反射），再按新方式重新注入，
  **不需要重启 engine**。`config_watch::diff` 会列出
  `注入方式 inject_mode: standard -> reflective（立即生效：旧常驻实例会先卸载，再按新方式注入）`。
- 独立 `wxlink-bot` 启动时与热重载时同样应用；直连 CLI（`discover` / `send` /
  `resident on` 等）启动时也读同一份 `bot-config.toml` 的 `inject_mode`。
- 值只认 `standard`（也接受 `loadlibrary` / `load_library` 拼写）与 `reflective`，
  大小写不敏感；其它值 `BotConfig::validate()` 会报错；engine 用 `parse_host`
  读取时若解析失败则 `apply_config_inject_mode` 返回 `None`，不覆盖旧值。
- 状态可从 `status.injector.mode` / `mode_source` 与 `resident.instance_mode` 读到
  （见 docs/GUI-PROTOCOL.md），`wxlink resident`、`wxlink resident on/off`、
  `wxlink doctor` 也会显示当前注入方式与驻留实例方式。

### 方式二：环境变量 `WXLINK_INJECT_MODE`（临时覆盖，最高优先级）

所有宿主共用同一个环境变量（engine / CLI / bot / GUI 启动时继承）：

```powershell
$env:WXLINK_INJECT_MODE = "reflective"
wxlink-engine.exe
```

直连 CLI 时：

```powershell
$env:WXLINK_INJECT_MODE = "reflective"
wxlink send "文件传输助手" "hello"
```

- 只认 `reflective`（大小写不敏感）与 `standard` / `loadlibrary`。未设置、其它值、
  拼错一律退回配置值（配置也没有则默认 LoadLibrary）注入，不会静默切换加载方式。
- 环境变量是**宿主注入方的选择**：payload 自己不需要知道（它从配置块魔数判断
  自己是不是被反射加载的），所以不需要文件标志。
- 配套的手工注入入口：`inject.exe <pid> <dll> --reflective`，输出协议与默认路径
  一致（成功行以 `[inject] OK ` 开头），宿主无需改解析逻辑。

### 哪些接入方会生效

| 接入方 | 怎么选 | 说明 |
|---|---|---|
| GUI / engine | 配置编辑器「注入方式」切到反射加载并保存（或 `bot-config.toml` 写 `inject_mode = "reflective"`）；环境变量只在**启动 engine 之前**设 | engine 启动读取配置并写入 core；保存/热重载改 `inject_mode` 会先停旧常驻实例、再按新方式重注（`resident` 开着时立刻生效）；`status.injector.mode` / `mode_source` 可核对当前值 |
| 直连 CLI | 配置文件 `inject_mode = "reflective"`，或终端设 `$env:WXLINK_INJECT_MODE = "reflective"` | `discover` / `send` / `resident on` / `resident off` 都走 `wechat::inject`；CLI 启动时只读解析 `--config`/`--data-dir`/`--use-runtime` 对应的配置，不建目录 |
| 独立 bot | 配置 `inject_mode = "reflective"`，或启动前设同一环境变量 | 启动与热重载时同步到 core；热重载切换方式会先收掉旧常驻实例并清预热标志 |
| MCP | 无需单独设置 | MCP 的实时业务实际转发给 engine，最终注入方仍是 engine |
| 已安装布局（`wxlink install`） | 同上 | `tools/inject.exe`、`wxlink_payload.dll` 用同一份实现；`inject.exe` 是运行时子进程，环境变量自动继承 |

- 反射模式下 `wxlink modules` / `resident status` / `doctor` 的「模块表」一栏会显示
  0 份，同时单列「反射实例: 在场（基址 …）」——这是预期形态，不是卸载失败。
- `bot-config.toml` 的 `inject_mode` 与 `resident` 相互独立：`resident=false` 时
  每次写操作都单次注入（按所选方式加载并自卸）；`resident=true` 时常驻泵按所选
  方式驻留。
- 已知边界：反射加载不经加载器，不会触发 DLL 的 TLS 回调；`FreeLibraryAndExitThread`
  不走，卸载由 payload 自己的共享机器码完成（见上）。

## 映射流程（`crates/wxlink-inject/src/reflective.rs`）

1. 本地读 DLL 文件，按节表构造内存镜像（头 + 各节按 `VirtualAddress` 摆放）；
2. `VirtualAllocEx` 分配 `SizeOfImage`（优先首选基址 `0x180000000`）；
3. 应用 `IMAGE_REL_BASED_DIR64` 重定位（`delta = 远端基址 - 首选基址`）；
4. 解析导入表：在**本进程** `LoadLibraryA + GetProcAddress` 得到地址写进 IAT
   （系统 DLL 跨进程共享 ASLR，基址一致）；
5. 静态 TLS 配置（见下节）；
6. 整块 `WriteProcessMemory`，再按节特性 `VirtualProtectEx` 设置 RW/RX/RO
   （头只读；`IMAGE_SCN_MEM_EXECUTE/READ/WRITE` 映射成对应保护位）；
7. `CreateRemoteThread` 调到导出的 `wxlink_reflective_boot(base)`。

## TLS 适配（`crates/wxlink-payload/src/reflective.rs`）

实测（Windows 11 26300）：

- 线程的 `gs:[0x58]` 指向加载器按静态 TLS 模块数分配的向量；反射模块不在加载器
  视野里，写容量外的槽位会踩坏堆（`0xC0000374`）；
- `TlsAlloc` 返回动态 TLS 索引，和静态 TLS 索引不是同一张表，不能混用；
- 把 `gs:[0x58]` 换成私有向量后，线程退出前**必须换回原向量**，否则 ntdll 会
  释放错的堆块直接崩（已实验复现）；
- 静态向量容量随系统已加载的静态 TLS 模块数增长（小进程只够 38 个槽位，
  微信这种 64 个静态 TLS 模块的进程 ≥400 个）；所以不能假设槽位够用。

做法：注入器枚举目标进程现有静态 TLS 索引的最大值 `max`，取 `K = max + 64`
（留间隙避免与之后新加载的 TLS 模块撞索引），把镜像里的 `_tls_index` 改写成 `K`，
把导出变量 `WXLINK_REFLECTIVE_CONFIG` 写成 `{MAGIC, K, max+1, 0}`。

payload 的线程（worker / 心跳 / 看门狗）在入口 `enter_thread()`：分配私有向量
（拷贝原向量前 `copy_count` 个槽位、`[K]` 指向本线程的 TLS 模板副本），把
`gs:[0x58]` 换到私有向量；退出前 `leave_thread()` 释放块并换回原向量。静态 TLS
引用只在 panic / CRT 路径（`std` 的 `panic_count` 等）用到，正常路径不碰。

## 卸载（共享机器码页 + 每镜像数据页）

镜像同时被 boot 线程和 worker 线程使用，必须两条线程都离开镜像代码后才能
`VirtualFree`。第一版把活跃线程计数放在镜像静态变量里：线程先减计数、再执行
`leave_thread()`，减到 0 的线程立刻释放镜像，而另一条刚减完计数的线程可能还停在
镜像内的指令上——循环注入实测第二次注入 `0xC0000005`（第一次赢在时序上）。

现在的结构（全部在镜像外）：

- **共享机器码页**（每进程一页 RX，`global_asm!` 定义、写入后立即
  `VirtualProtect(PAGE_EXECUTE_READ)`，页首魔数 `WXLC` + 布局版本，靠
  `VirtualQuery` 找回复用）：不含任何镜像相关常量，所有参数（`.pdata` 地址、
  镜像基址、数据页地址、`RtlDeleteFunctionTable` / `VirtualFree` / `ExitThread`
  地址）都在数据页里。
- **每镜像数据页**（一页 RW）：活跃线程计数初值 2（boot + DllMain 起的 worker）、
  上面那些参数、以及镜像内 `final_cleanup` 的地址。

每个线程离开前：删自己有 token 的存活标记（见下）→ `leave_thread()` 还原 TLS →
跳共享机器码：`lock dec` 计数；非 0 直接 `ExitThread`；减到 0 的是最后离开的线程，
它回调镜像内的 `final_cleanup`（补一次 CRT 入口 `DLL_PROCESS_DETACH`，让静态 CRT
走完终止/回收），然后注销 `.pdata`、`VirtualFree` 镜像与数据页、`ExitThread`。

> 实测：没有 `final_cleanup` 时每注入一次进程私有内存涨约 20KB（静态 CRT 每实例
> 的堆状态在镜像释放后成了无主内存）；补上后 60 次注入私有内存稳定在 ~250KB。
> 共享机器码页是进程中唯一长期常驻的反射痕迹（4KB RX，无 RWX）。

## 反射态存活判定（宿主侧）

反射镜像不在模块表里，`wxlink modules` 看不见它，宿主也不能用模块枚举判断它是否
还在。payload 在进程存活期间写 `%TEMP%\wxlink-resident-reflect-<微信pid>.json`
（`{pid, base, token, mode}`），卸载前自己删除；名字以 `wxlink-resident` 开头，
天然在 `cleanup_old` 的豁免前缀里。

- `reflective_module_present(pid)`：标记文件存在即「反射实例在场」；
- `resident_module_present(pid)`：`payload_modules(pid)` **或**反射标记，模块枚举
  看不见反射实例时靠它兜底；
- `shutdown_resident`：除了等模块消失，也等反射标记消失（超时计入「残留」）；
- `wxlink modules` / `resident status` / `doctor`：把反射实例计入「进程里有一份
  我们的代码」的份数，并在输出里单列「反射实例: 在场（基址 …）/ 不在场」。

多实例边界：同一 pid 下可能并发存在多个反射实例（常驻泵抢不到 `ResidentGuard`
的第二个实例也会走到退出路径），所以标记带每实例 token，且 resident 模式的标记
不会被后启动实例覆盖；删除时 token 不一致就不删。

## 边界与验证记录

- 非微信测试进程（`C:\wxl_probe\cfgtarget.exe`，`/guard:cf` 开启，与微信主进程
  相同的 CFG 缓解）：单次、常驻、心跳、shutdown、15 次连续注入、60 次注入内存
  平稳、40 次注入无失败。
- **真实微信单次验证（2026-12-26，微信 4.2.1.57，主进程 pid 26884，经用户授权）**：
  `inject.exe 26884 wxlink_payload.dll --reflective` 一次，注入前后 5 个 `Weixin`
  全部 `Responding=True`；payload 日志 `反射加载模式` → `没有待处理请求` →
  `self-unloading`；主进程模块数前后都是 149（`wxlink_payload` 不在模块表里），
  无崩溃报告、存活标记已清理；进程里只剩 4KB 共享 RX 机器码页这一处反射痕迹。
  **仅验证了「无待处理请求」的单次加载/卸载路径**；带请求的执行、常驻循环、
  shutdown 等路径仍只在测试进程验证过。注意 `engine::ensure_resident_for_send()`
  和独立 `wxlink-bot` 的 `ensure_resident_for_live_send()` 会在首次真发消息时自动
  启用常驻模式，因此启用反射模式后发第一条消息就会进入尚未真机验证的「反射 +
  常驻 + 带请求」路径。对微信再启用或做常驻/bot 前应重新确认
  `Responding=True` 与模块表干净。
- 反射加载不触发 DLL 的 TLS 回调（当前 release `wxlink_payload.dll` 的 TLS 回调表
  为空，首项为 `0`）；`DllMain` 仍由 CRT 入口正常调用。
- 反射模式依赖 CFG 进程里 `CreateRemoteThread` 能指向非 CFG 内存（已用
  `/guard:cf` 测试进程实测通过；`SetProcessValidTargets` 该环境返回 0 不可用，
  未使用）。
