# 外部 UIA＋窗口消息路线

> 状态：实验性备用通道，已在微信 **4.2.1.57** 的正常单聊窗口实测。
> 这条路线不注入、不加载 payload、不碰微信数据库，也不需要 engine 在跑。
> 它读取的是**当前可见界面**，写入会让微信自己激活到前台。

## 为什么有这条路

主写入链路仍是 `wxlink-engine → payload`（2026-12-24 起 GUI/engine 真发默认自动开启常驻复用：首次预热注入一次后持续驻留，不再每条消息单独 LoadLibrary+FreeLibrary，也不空闲自动卸载），读取仍是独立 SQLCipher 只读快照。
UIA 路线解决的是另一类问题：数据库快照看不到“此刻窗口里实际显示什么”，
而有些环境不适合加载 payload。于是把“看界面、切会话、写草稿、点发送”做成
纯外部自动化：Windows UI Automation 负责定位和读，`PostMessageW` 负责输入。

它**不是**微信内部协议，也不经过 engine。`wx_uia_send` 与 CLI `wxlink uia send` 要分开看：

- CLI `wxlink uia send` 面向本机操作者：不经 engine IPC，不受 `[mcp]` 开关约束（本机 GUI 直执 UIA 控件也不读 bot `allow`）；开启 [访问控制](ACCESS-CONTROL.md) 后统一受 `send_message` 能力约束（默认 `enabled=false` 时不拦）。注意与 CLI `wxlink send` 区分：`wxlink send` 直连 payload 始终强制 `bot-config.toml` 的 `allow` 白名单。
- MCP 工具 `wx_uia_send` / `wx_uia_draft` 面向 AI 客户端：默认 `enable_uia_write=false` 时**从 `tools/list` 隐藏且调用拒绝**；显式开启后强制同一 `bot-config.toml` 的 `allow` 白名单（支持标题只读反查 wxid）、`wx_uia_send` 非 dry_run 原子限流预占与发送审计。
- UIA 不用 RVA 偏移，所以不适用注入用的版本护栏；手动 MCP/CLI 调用不走 bot 的 `draft_mode` 审批队列。只按界面标题精确匹配目标；不能与 `wx_send` 自动同时调用，否则同一条消息可能发两遍。

## 结论先行：哪些事能做到

| 能力 | 读取方式 | 写入/动作 | 会抢前台？ |
|---|---|---|---|
| 状态 `status` | UIA 原始树属性 + `ValuePattern.CurrentValue` | 无 | 否 |
| 可见会话 `chats` | `ChatSessionCell` 的可访问名称 + 选中模式 | 无 | 否 |
| 可见消息 `read` | 消息列表可视项 | 无（默认不滚动） | 否 |
| 历史页 `read --history N` | 上翻后的多帧快照对齐去重 | 投递纵向滚轮，最后滚回最新 | 实测不抢，但不保证所有窗口状态 |
| 搜索 `search` | UIA 读结果浮层 | `ValuePattern` 写前缀＋投递字符触发；清空＋投递 Esc 关闭浮层 | 通常会把微信激活 |
| 打开 `open` | 搜索结果确认 | 结果项 `LegacyIAccessible.DoDefaultAction` | 会 |
| 草稿 `draft` / `clear` | `ValuePattern.CurrentValue` 读回 | `ValuePattern.SetValue` | 会 |
| 发送 `send` | 发送前后状态机确认 | ValuePattern 写草稿＋顶层窗口鼠标消息点发送 | 会 |

**不会移动物理鼠标指针，不使用实体键盘，不调用 `SendInput` / `mouse_event` /
`SetCursorPos`。** “不移动指针”不等于“用户完全无感”：微信收到点击消息后会
自己激活到前台，Windows 虚拟桌面实验里当前桌面会切回微信所在桌面。

## 为什么选 A：虚拟桌面挡不住自激活

研究过把微信留在另一个虚拟桌面、从当前桌面读取并投递消息：

- 从另一桌面用 `ElementFromHandle` 仍能读到原微信窗口的 UIA 树；
- `PostMessage(WM_MOUSEMOVE)` 不会切桌面；
- 但 `PostMessage(WM_LBUTTONDOWN)` 后约 0.14 秒，当前虚拟桌面会立即切到微信
  所在桌面，说明是微信/Qt 在按下时自激活，不是我们移动了鼠标。
- 也试过独立 Win32 桌面里的 helper；默认桌面的进程不能跨桌面给它投消息
  （`ERROR_INVALID_HANDLE`）。搬活进程到另一个桌面不受 Windows 支持。

所以路线 A 接受“写入时微信自己抢前台”，换取不注入、不新开微信实例、不改
系统输入状态。没有继续做隐藏桌面或虚拟桌面绕过。

## 微信 4.2.1.57 的 UIA 事实（实现依据）

### 窗口与性能

- UIA 报告的 `ClassName = mmui::MainWindow`、`Name = 微信`；**实际的 Win32
  窗口类不是这个字符串**。所以不能用 `FindWindowW("mmui::MainWindow")`，
  `wxlink-uia` 从 UIA 根的直接子窗口按 UIA 类名找，再从
  `CurrentNativeWindowHandle` 拿真实 HWND。不要写死 HWND/PID。
- UIA `BoundingRectangle` 是物理屏幕像素。进程按 Per-Monitor DPI 感知；
  Win32 客户区坐标由 `ScreenToClient` 从物理屏幕点换算，不直接拿 UIA 坐标减窗口原点。
- **必须走 Raw View**。Qt 原始树里混有无障碍占位节点，读 `CurrentControlType`
  或下一个兄弟就报错。遍历要逐节点丢弃无效项，不能因为一个占位节点抛错就放弃整棵树。
- 原始节点数只用于诊断：公众号页一百出头，普通单聊一百多，独立
  `ChatSingleWindow` 和搜索浮层会改变数量。不要按数量判断页面或写死元素下标。

### 控件识别

| 对象 | 稳定识别 | 说明 |
|---|---|---|
| 会话列表项 | `mmui::ChatSessionCell` + `AutomationId=session_item_<标题>` | `Name` 把标题、摘要、时间、免打扰用换行拼在一起；摘要本身也可能换行 |
| 搜索输入 | `mmui::XValidatorTextEdit` | 支持 Value/Legacy 等模式；按类名找，不靠位置 |
| 当前会话标题 | `mmui::XTextView`，AutomationId 含 `current_chat_name_label` | 主面板显示的标题，是发送目标校验的一部分 |
| 消息列表 | `mmui::RecyclerListView`，AutomationId `chat_message_list` | 虚拟回收视图，只暴露视口里的项 |
| 文本消息 | `mmui::ChatTextItemView` | `Name` 是气泡可访问文本（可能含链接原文） |
| 图片消息 | `mmui::ChatImageItemView` | `Name` 只有占位“图片”；**没有路径、内容或方向** |
| 时间分隔 | `mmui::ChatItemView` | 如星期、时分；它是分隔项，不是消息正文 |
| 聊天输入框 | `mmui::ChatInputField`，AutomationId `chat_input_field` | 用类名/aid，不靠 `Name`（不同窗口形态会变） |
| 发送按钮 | `mmui::XOutlineButton` 且是按钮、`Name=发送` | 有同名子文本节点，不能只按名字找不到按钮 |
| 搜索浮层 | `mmui::SearchContentPopover` | 普通 Qt 子节点，不是另一个顶层文档 |
| 功能搜索结果 | `mmui::XTableCell`，aid `search_item_function_<标题>` | 可用 Legacy 默认动作打开会话 |
| 聊天记录命中 | `mmui::SearchMessageCellView` | 暂只做只读列表，不取完整命中正文 |

`mmui::XTabBarItem` 自定义导航、发送按钮等对 `InvokePattern` 返回成功但界面
不变；`LegacyIAccessible.DoDefaultAction` 对发送按钮也无效。**动作 API 返回
成功不是业务成功**。本项目所有写动作都由回读状态确认。

### 写入链路为什么这样设计

1. **聊天写草稿**用 `ValuePattern.SetValue`：对 `ChatInputField` 实测能写
   Unicode 文本并读回；比逐字符投递更稳、更快。它会把微信激活到前台，所以
   `dry-run` 也会改变焦点，只是不点击发送。
2. **搜索触发**不能只 `SetValue`：那只改文字、不建立实时查询。实现先写去掉
   首字符的剩余部分，再向顶层 HWND 投递第一个字符的 `WM_CHAR`，让 Qt 走一次
   编辑变更并弹出结果浮层。首字符要求是单个 UTF-16 码元；emoji 等代理对首字符
   直接拒绝，不冒险拆半输入。
3. **发送点击**向顶层 HWND 投递 `WM_MOUSEMOVE → WM_LBUTTONDOWN → WM_LBUTTONUP`。
   往渲染子窗口 `MMUIRenderSubWindowHW` 投无效。`PostMessage` 返回成功只表示
   入队，要轮询回读。发送按钮被禁用的空草稿状态是稳定探针。
4. **清空搜索框** `SetValue("")` 后结果浮层仍在；实测投递 `WM_KEYDOWN/UP` 的
   `VK_ESCAPE` 才关闭。只有检测到浮层还在时才发 Esc，避免在普通聊天误按。
5. **历史翻页**向消息列表中心的屏幕坐标投递 `WM_MOUSEWHEEL`（注意该消息
   lParam 是屏幕坐标，delta 在 wParam 高 16 位）。只读 UIA 的 Python 前台
   对照实验里，投递滚轮时前台保持在自己的窗口；但这是实测现象，不当作所有
   状态下的硬保证。

## 发送状态机与失败语义

`wxlink_uia::Uia::send_text(target, text, options)` 的顺序：

1. 当前主面板标题已经是 `target` 就不导航；否则搜索并选标题完全相等的功能项，
   用 Legacy 默认动作打开，轮询直到当前标题等于目标、搜索浮层消失。
2. 再核对当前标题；定位输入框，读出**发送前已有草稿**。
3. 已有草稿非空且与 `text` 不同时默认拒绝，不覆盖用户输入；只有显式
   `overwrite_draft` / `--overwrite-draft` 才覆盖。已有草稿正好等于 `text` 时
   视为已暂存，不重复写。
4. `SetValue(text)` 后读回草稿完全相等、发送按钮 `IsEnabled=true`；不满足就中止。
5. 若 `dry_run`：到此返回 `sent=false`，**不点击**。否则记下点击前微信是否在前台，
   向发送按钮矩形中心投递左键点击。
6. 最多约 3 秒轮询（每拍只读一次界面树快照同时取标题、草稿、按钮与同文条数，避免分次读取之间切会话拼出矛盾状态），只有同时满足以下三条才返回 `sent=true`：
   - 当前仍在目标会话（标题与 `target` 一致）；
   - 输入框读回为空且发送按钮 `IsEnabled=false`；
   - 当前消息列表里 `kind=text` 且正文完全等于 `text` 的可见条数**比点击前基线增加**。
   回执还记录 `foreground_before/after` 与实际确认耗时。

失败分类：

- **超时后仍处于同一目标会话，且草稿仍原样等于投递文本、发送按钮仍可用** →
  `uia_state_mismatch`，视为点击未生效；只有这一分支代表“确认未发出”；
- **输入框清空或按钮禁用但未满足送达条件、切到其它会话/标题丢失、草稿被改成其它文字、连续读取失败或超时后其它不确定态** → `uia_send_uncertain`（code 固定，`retryable=false`）。
  消息可能已经真实送达，**禁止自动重试**，先读状态/消息人工核对；
- COM、超时、状态不符一律不自动重发。

可见文本基线说明：点击前先记录目标会话内同文可见条数，要求送达后计数增加，避免屏幕上
本就有一条相同文本（如「好的」）时把旧消息当成这次发送的证据；而切会话或用户中途改动
输入框导致的现场不可判定一律归入 `uia_send_uncertain`，不再误判为未发出诱导重发。三条合取
仍是界面级确认，不是数据库落库校验；回执不声称读到了消息 ID 或服务端 ACK。

**进程间互斥**：搜索、打开、草稿、发送、翻历史都先获取当前登录会话内的命名
互斥量 `Local\WxLink.Uia.Interface.Writer`，最多等 15 秒，拿不到返回
`uia_timeout`。这样两个 CLI/MCP 同时向同一窗口写入时不会都看到空草稿、各自点击
一次；后到者在前者完成后重新读状态，若看到不同的已暂存草稿会按规则拒绝覆盖。
它只约束配合使用 `wxlink-uia` 的进程，**管不到**用户手动操作、其他自动化工具或
engine 的注入发送；没有跨进程持久 idempotency key，也不替代发送后的核对。

## CLI

仅默认（host）构建包含，离线 `--no-default-features` CLI 不包含此命令。
所有输出都是 JSON，失败时 stdout 有 `{ok:false,code,message,retryable}`，stderr
有可读错误，退出码 1。`--json` 接受但不改变输出（为脚本对称保留）。

```powershell
wxlink uia status
wxlink uia chats
wxlink uia read
wxlink uia read --history 3 --pause-ms 180
wxlink uia search "文件传输助手"
wxlink uia open "文件传输助手"
wxlink uia draft "这是一段暂存文字，不会发送"
wxlink uia clear
wxlink uia send "文件传输助手" "测试文字" --dry-run
wxlink uia send "文件传输助手" "测试文字"
```

- `--hwnd <十进制或0x十六进制>` 可指定另一个 `mmui::MainWindow`；默认从 UIA
  根查找当前桌面的主窗口。
- 文本以 `--` 开头时在文本之前先写一个 `--` 终止选项解析；更好的办法是用
  PowerShell 单引号原样传递。`--dry-run` 只暂存草稿但仍会激活微信。
- `draft` 的空字符串清空；`clear` 是显式空草稿快捷方式。
- `send` 顶层对象含 `ok/route/injects/foreground_side_effect/receipt`；真正送达
  看 `receipt.sent && receipt.ok`，回执详见上一节。

## MCP

新增 7 个 **本地** 工具（总数 33 → 40），不转发 engine、不需要 engine 运行：

| 工具 | 参数 | 作用 |
|---|---|---|
| `wx_uia_status` | `hwnd?` | 外部 UIA 状态、当前会话、草稿摘要、按钮/浮层/前台状态 |
| `wx_uia_conversations` | `hwnd?` | 可见会话列表（标题、摘要、时间、免打扰、选中、矩形） |
| `wx_uia_messages` | `history_pages?`, `pause_ms?`, `hwnd?` | 可见消息或滚动聚合历史（只读） |
| `wx_uia_search` | `keyword`, `hwnd?` | 实时搜索，返回功能项/聊天记录命中，随后清理浮层 |
| `wx_uia_open` | `conversation`, `hwnd?` | 按显示标题切会话，确认主面板标题 |
| `wx_uia_draft` | `text`, `hwnd?` | （默认关闭，需 `[mcp].enable_uia_write=true`）写/清草稿并读回，不发送；非空过 `allow`；会激活前台 |
| `wx_uia_send` | `target`, `text`, `dry_run?`, `overwrite_draft?`, `hwnd?` | （默认关闭，需 `[mcp].enable_uia_write=true`）外部界面发送；强制 `allow`、限流预占与审计 |

参数类型/范围错误走 JSON-RPC `-32602`；运行期错误在工具结果里 `isError=true`，
`code` 为 `uia_window_not_found`、`uia_control_not_found`、
`uia_pattern_unavailable`、`uia_state_mismatch`、`uia_timeout`、
`uia_send_uncertain` 或 `uia_failed`；未开启 MCP 开关或被 `allow`/限流拦截时返回 `uia_write_disabled`、`not_allowed` 或 `rate_limited`。`wx_uia_send` 是备用界面通道，不应被
自动回复/bot 当作 `wx_send` 的透明替代；两条链路同时自动发会造成重复。

## 数据模型边界

- 会话：`title/preview/time/muted/selected/automation_id/bounds`。标题取首行；
  末尾“消息免打扰”作为标记；倒数一行只在像时间时才归为 `time`，否则保留在
  摘要里。标题为空（例如不换行空格）时回退 `session_item_` 后缀。摘要可能是
  多行，保留换行，只去掉尾部空白。
- 消息：`kind=text|image|time|other` + `text/class_name/bounds`。只读当前可见
  回收项；UIA 没有发送方向、消息 ID、发送人、媒体文件路径。图片气泡的名字
  只是“图片”，不要把它当 OCR 或图片内容。未观察到的消息控件归 `other` 或
  不保证出现。
- 历史合并：相邻滚轮帧不是按集合去重。新帧（更早）的后缀与已知序列的前缀找
  最长重叠，只把前面的新增项拼进去。连续两条相同“OK”是有意义的，集合去重会
  丢一条；最长重叠会按位置保留。完全不重叠时宁可保留整帧（可能重复），也不
  跳过中间内容。`pages_scanned` 是界面实际变化的步数；`reached_top=true`
  表示界面不再变化（在页数上限前到达顶部）；结束时反向滚轮回起始最新视口，
  回不去则报 `uia_state_mismatch`。`visible_start` 是起始最新视口在合并序列中
  的起点。最多 100 页，`pause_ms` 0–5000，默认 180。单次 `history` 翻页总墙钟预算为 30 秒，结束后的回滚恢复预算上限为 5 秒；预算耗尽会提前停止翻页并返回已合并的部分结果，此时 `reached_top=false`（不会把预算耗尽误报成到达顶部）。

## 实测记录（2026-12-24，微信 4.2.1.57）

仅公开结构和自测文本，不记录具体联系人/聊天内容。

- 原生 Rust debug CLI：`status` 命中真实主窗口（运行时 HWND/PID 不写死），
  5 个 `Weixin` 进程全程 `Responding=True`。只读原始树可读 11 个可见会话。
- `open` 从公众号经实时搜索切到自用“文件传输助手”，约 1.86 秒；只调用外部
  UIA 和投递消息，无 engine、无 payload、无物理输入。
- `read` 读到 7 个可见项（文本/图片占位/时间分隔）；`read --history 3`
  实际上翻 2 步到顶，合并 9 项（保留起始 7 项），`restored_to_bottom=true`，
  整次约 2.97 秒。
- `draft` 写入 38 字符自测文本，读回一致且发送按钮启用；`clear` 后草稿长度 0、
  按钮禁用。独立 `search` 返回 1 个功能项与聊天记录命中原型，随后浮层关闭。
- `send --dry-run` 写入暂存草稿约 0.50 秒，返回 `sent=false`；再用不同文本不带
  `--overwrite-draft` 调用被拒绝，原草稿仍完整保留。之后已清空。
- 从公众号状态调用 `send "文件传输助手" ... --dry-run`：先自动搜索切会话再暂存，
  全程约 1.26 秒，`opened_chat=true`、`sent=false`；随后清空并切回公众号还原。
- 互斥量实机竞争：同时启动两个 `send --dry-run` 写不同自测草稿，全程约 1.35 秒；
  恰好一个成功自动打开并暂存，另一个串行等到后返回 `uia_state_mismatch`（拒绝
  覆盖不同草稿），状态确认只保留胜者的草稿、没有点击发送。随后清空并还原公众号。
- 真正发送只给本人“文件传输助手”一条
  `WxLink Rust UIA verified send 2026-12-24`：CLI 全程约 0.76 秒，回执
  `sent=true/dry_run=false`，界面证据 `draft_cleared=true`、`send_disabled=true`、
  `text_visible=true`，从点击到确认约 199 ms。未向其他联系人或群聊发送。
- 本轮真实发送共新增 1 条（上述 Rust 原生实现验证）。更早的 UIA 探索轮在同一个
  自用会话已有若干带 `WxLink UIA ... 2026-12-24` 的自发探针；它们不是注入链路
  或数据库改写产生的。
- 原生 MCP debug 二进制 stdio 冒烟：`initialize` 成功，`tools/list` 40 个，
  7 个 `wx_uia_*` 均在，stderr 0 行。`wx_uia_status`、`wx_uia_messages`
  真机返回 `isError=false`；`wx_uia_draft` 写入自测文本后 status 读回一致、
  `sent=false`，空文本调用后草稿长度 0、按钮禁用；`wx_uia_search` 得到 1 个
  功能项与 3 个聊天记录命中，随后 status 确认 `search_popup=false`；缺必填
  `text` 返回 JSON-RPC `-32602`。MCP 进程本身不常驻保存界面对象。

验证边界：这是 debug 构建 + 真机只读/最小自测写入，不等于 Release 发布验证；
未测群聊、语音/视频/文件/引用等富媒体、折叠窗口、锁屏、多显示器负坐标、多个
微信实例、其他微信版本。读取的可见文本是真实个人数据，CLI/MCP 输出可能含
隐私，不应直接贴到公开日志。
