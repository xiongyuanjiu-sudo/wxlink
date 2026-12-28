# LLM 调用配额

> 防止账单失控。默认**就是启用的**。

## 为什么必须有

LLM 按量计费。自动回复跑一整晚，账单会悄悄涨上去，
而用户第二天才发现。

三种真实的失控场景：

| 场景 | 后果 |
|---|---|
| 有人连续发 100 条消息 | 100 次模型调用 |
| 群里有 10 个人聊天 | 每条都触发一次 |
| 模型返回很长内容 | 按 token 计费，成本翻倍 |

## 为什么默认启用

用户往往在**账单出来之后**才想起来要限制，那时已经晚了。

所以默认就带上限（30 次/小时、200 次/天、5 元/天），
想完全放开需要显式关掉。

## 配置

```toml
[llm.quota]
enabled = true        # 默认 true
calls_per_hour = 30   # 每小时上限
calls_per_day = 200   # 每天上限
daily_cost = 5.0      # 每天花费上限（元）
```

不写 `[llm.quota]` 段 = 用上面的默认值（**依然有上限**）。

## 三重限制

| 限制 | 防什么 |
|---|---|
| `calls_per_hour` | 有人刷屏 |
| `calls_per_day` | 长期失控 |
| `daily_cost` | 真金白银 |

三层**同时**生效，任何一层超限都拒绝调用模型，
自动降级到兜底回复（不会让 bot 沉默）。

## 状态落盘

持久主本（不在 `%TEMP%`，不怕系统清理临时目录）：

```text
%LOCALAPPDATA%\WxLink\shared-state\wxlink-llm-quota.json
```

同时 `%TEMP%\wxlink-llm-quota.json` 作为兼容镜像同步维护（详细合并与锁顺序见[共享计数的更新规则](RATE-LIMIT.md#共享计数的更新规则)）。按**本地自然日/自然月**滚动台账。启用新运行目录、`--data-dir` 或便携目录时仍共享此持久文件，避免切换配置或清理 TEMP 重置用量与账单；测试隔离可用环境变量 `WXLINK_SHARED_STATE_DIR` 指向临时目录。可用 [只读路径诊断](engineering/development.md#核对实际路径) 核对位置。状态目录与临时文件在 rename 前都会收紧为当前用户私有 ACL。

启用配额时，计数文件损坏会阻止模型调用（fail-closed，绝不覆盖坏文件）。

### 并发原子预占（防多 worker 穿透配额）

`LlmRunner` 在发起 HTTP 请求前调用 `reserve_at` **原子预占**，在同一文件锁内完成检查并写入一条预占记录（存进 `QuotaState.reservations`，旧 JSON 无此字段时按空处理）：

- **费用检查**：按量计费（`metered`）用预估 token 单价计算预估成本 `est_cost`，若 `cost_limit` 生效则要求 `used_cost + est_cost <= cost_limit`——4 个并发 LLM worker 也不会同时挤过 `daily_cost`；`free` / `subscription` 模式预估现金成本为 0。
- **次数检查**：小时/日调用次数上限把未完成的在飞预占一并计入。
- **成功提交与失败释放**：请求成功返回后 `commit` 在同一锁内删除预占并写入正式 `apply_call_record` 用量；请求失败、取消或 `LlmRunner` 提前返回时 `QuotaReservation` Drop 自动删除预占，不虚扣配额。
- **崩溃残留清理**：进程被强杀来不及 Drop 的预占带时间戳，超过 600 秒 TTL 后由后续持锁写入自动清理，不会永久吃掉配额。
- **只读检查**：`check_at` / 配额状态快照把在飞未过期预占并入当前用量展示，但本身只读不写盘、不新建锁文件。

### 为什么必须落盘

bot 是常驻进程，但会被重启（改配置、升级、崩溃恢复）。
计数只在内存里的话，重启就清零 —— **重启十次配额就翻十倍**，完全失去意义。

### 为什么用本地时间

配额是给人看的，「今天的配额」应当按用户所在时区的自然日算。
用 UTC 的话，中国用户在早上 8 点才会重置，很奇怪。

## 模型费用是怎么精确计算的（按模型单价 + 缓存命中 token）

流式请求带 `stream_options.include_usage = true`（端点支持时会在最后一个 usage 分片返回真实 token 数）：

- **单价单位统一为「人民币元 / 百万 tokens」**，每个模型（主模型与每个 `[[llm.fallback_models]]` 备选模型）可以单独配覆盖价：

  | 键 | 含义 |
  |---|---|
  | `price_input` | 输入未命中缓存单价（元/百万 tokens） |
  | `price_cache_hit` | 缓存命中输入单价（元/百万 tokens）；只填 `price_input` 未填它时：已知缓存价模型用内置命中价，未知模型保守跟随输入价 |
  | `price_output` | 输出单价（元/百万 tokens） |

- **单价优先级**：模型条目上显式的 `price_*` 覆盖 > 内置人民币模型参考价（按模型名前缀匹配，如 `deepseek-chat` / `deepseek-reasoner` 默认参考 输入 2.0 / 命中 0.2 / 输出 3.0 元每百万，`qwen-*`、`glm-*` 常见型号也有参考价）> 保守默认兜底价（输入 2.0 / 命中 2.0 / 输出 8.0 元每百万）。
  内置价只是本地记账参考（厂商调价或活动价请以官网为准），不准时填 `price_*` 覆盖即可；外币模型不硬编码汇率，未覆盖时按保守默认价估算。
- **按真实 `TokenUsage` 分开计费**：`TokenUsage` 支持 `cache_hit_tokens`（兼容 `prompt_cache_hit_tokens` 别名）与 `cache_miss_tokens`（兼容 `prompt_cache_miss_tokens`）。
  公式：`花费 = (命中数 × price_cache_hit + 未命中数 × price_input + 输出数 × price_output) / 1,000,000`。
  防御性夹紧：命中数不超过 `prompt_tokens`，命中+未命中合计也不超过 `prompt_tokens`，异常值不会算出负数或天价。
- **端点没返回 `usage`**：回退到区分中英文的 `estimate_tokens`（CJK/ASCII 估算）+ 带图张数附加估算来算 token，再乘该模型单价——不再按「统一字符数 / 1.5」漏算，也不会「没给 usage 就免费」。
- **谁在哪个模型上答的，就记在谁的账上**：主模型失败切到备选模型时，token 与现金费用只记在实际成功返回的那个模型的名下；失败的通道不会产生 `usage` 成功账单。

### 三种计费模式（`billing_mode`）

主模型 `[llm]` 和每个备选模型 `[[llm.fallback_models]]` 都支持可选 `billing_mode`（不写默认 `"metered"`）：

| `billing_mode` | 含义 | 现金 token 账单 `cost_today` | 次数/token 台账 |
|---|---|---|---|
| `metered`（默认） | 按量 API 计费 | 按上面公式累计现金 | 累计 |
| `subscription` | 包月订阅模型（只需写 `billing_mode = "subscription"`，无需其它套餐字段） | **记 0 元**（避免把已付月费再按 token 扣一遍、误触 `daily_cost`） | 累计 token 与次数 |
| `free` | 本地免费模型（如 Ollama） | **记 0 元** | 累计 token 与次数 |

**为什么不做本地「订阅套餐窗口额度管理」**：各平台的包月套餐限制规则经常变（滚动窗口、周额度、模型倍率、官方额度查询接口各不相同），本机手工配「每 5 小时 N 次」再自己数成功次数既不准也过时——数不准其它客户端的用量，也跟不上厂商规则变化，还会在本地误判额度耗尽提前切模型。
因此本项目**只按计费模式记账**：包月模型设 `billing_mode = "subscription"` 后现金 token 账单记 0、不做本地套餐窗口拦截；套餐额度以厂商官方后台/接口为准，真被平台限流（429）时按下面的限流/故障转移规则处理。

`llm.quota.daily_cost` 校验为非负有限数值（填 NaN 或负数会在启动/保存校验时报中文错误，而不是让 `>=` 比较恒 false 静默失效）。0 仍是合法的「立即拦截所有花费」值，`calls_per_hour = 0` 等原有拦截语义保持不变。

> 兼容说明：旧的 `[[model_subscriptions]]` 段与模型上的 `subscription_plan` 键已删除。手写配置若仍保留它们，严格解析会报「未知字段/未知段」错误；在 GUI 表单里保存一次会自动清除这些旧键并保留 `billing_mode`。

---

## 模型目录与账户余额查询（`bot_models` IPC / GUI 按钮）

配置表单「模型与生成」分区的「模型目录与账户余额」卡提供两个只读查询按钮（也会返回带价格与视觉提示的模型清单）：

- **「从端点拉取可用模型」**：向 `{base_url}/models` 发一次 **HTTP GET**（带 `Authorization: Bearer` 密钥；本地 Ollama 等无 key 端点也支持空 key），解析 `data` 数组并按模型名去重排序。返回每个模型的参考单价（内置人民币参考价或默认保守价标注）和「视觉」标签提示。点「选用」直接把模型名填入配置表单（保存后生效）。
  **不发送聊天补全请求、不消耗任何 token 费用**；支持用当前编辑中尚未保存的 `base_url` / `api_key`（`${ENV}` 环境变量引用由 engine 展开）。
- **「查询账户余额」**：请求 `/user/balance`（`base_url` 末尾的 `/v1` 会自动去掉再拼 `/user/balance`，兼容 DeepSeek 官方余额端点格式），展示账户总余额、赠送余额、充值余额与币种。若平台返回 404/405 不支持该接口，会给出中文说明引导去官网查看或用上方本地精确计费台账，不报错天书。

两个查询都走 engine 的 `bot_models` 协议（详见 [GUI-PROTOCOL.md](GUI-PROTOCOL.md#bot_models)）：线上 engine 主循环只读配置做毫秒级参数解析，**HTTP GET 放到独立 worker 线程执行**，慢平台 10 秒才回也不会卡住消息监控、发送和其它客户端。所有错误文本都会把 api_key 替换成 `***` 脱敏。

### HTTPS 传输层：SNI 单包过滤回退与错误可读性（`wxlink-ai/src/http.rs`）

`/models`、`/user/balance` 与聊天补全（流式/非流式）的 HTTPS 都共用 `http.rs` 的 WinHTTP/Schannel 客户端，因此以下机制对拉模型、查余额和真实自动回复模型调用同时生效：

- **WinHTTP 错误中文解码**：`0x80072EFE`（`12030` `ERROR_WINHTTP_CONNECTION_ERROR`）等常见错误码不再只给十六进制码，而是给出中文原因和排查方向（连接中止/重置、无法连接、DNS 失败、超时、根 CA 不受信任/自签证书、证书域名不匹配、证书过期、客户端证书、TLS 失败等），单条总长控制在 180 字符以内，保证上层 200 字符错误摘要截断也不会丢掉关键提示。
- **链路 SNI 单包过滤的自动回退（`12030` / `12029` 回退一次）**：国内云厂商机房的备案核查网关（如阿里云 `Beaver`）对未过备案域名常做**只匹配第一个 TCP 段内完整 SNI** 的 TLS 拦截——单包 ClientHello（Schannel/默认 OpenSSL 通常只有几百字节）会被直接 RST（即使本机开着 Clash/mihomo TUN，只要代理规则对该域名走 DIRECT，流量转发出去后仍会被同一网关 RST）；而 Chromium（含 Kyber/MLKEM 扩展、ClientHello 超 MTU 天然拆成多段）或 Go uTLS 客户端能穿过。单包被 RST 时 WinHTTP 依内部连接状态可能报 **`12030`（`ERROR_WINHTTP_CONNECTION_ERROR`）或 `12029`（`ERROR_WINHTTP_CANNOT_CONNECT`）**，这两种 HTTPS 连接错误都会自动回退一次（超时、DNS 失败、证书校验错误不回退）：在 `127.0.0.1` 随机端口起一个随本次请求销毁的本地 `CONNECT` 转发器（`SplitRelay`），只把首个 TLS 飞行拆成两段 TCP 写。**TLS 加解密与证书链/域名校验完全仍由 WinHTTP/Schannel 端到端执行**，转发器只接触密文、不读不写任何证书豁免标志、看不到 API key 明文；非 `CONNECT` 请求拒绝。正常 HTTPS 端点直连成功时不走回退，零额外开销；若回退也失败，错误信息在回退原因后附上直连的 Win32 码（总长控制在 180 字符内，不被上层 200 字摘要截断）。

## 什么时候计数（统一走 `LlmRunner`）

所有模型调用——**包括主回复、心情/长期记忆判断，以及 `bot_test` 的真调模型模式**——都统一经过 `LlmRunner` 包装层做「先查配额 → 调模型 → 成功才记账」，不再有任何一条绕过配额的后台调用：

- **心情判断也计配额**：以前心情判断免费偷跑，聊一轮实际调 2 次模型只记 1 次，账单是界面显示的近两倍。现在它计入 `calls_this_hour` / `calls_today` 和 `daily_cost`；运行时另在内存统计 `chat_calls` / `judge_calls` 分项计数，方便看清额度花在哪。
- 只有模型**成功返回可用结果**才记一次配额；网络失败、超时、429、401、JSON 解析失败不计配额（网络抖动不白扣额度）。
- 本地缓存/规则命中、纯 `context_only` 试算不调模型、自然不记配额。

### 为什么分成 check 和 consume 两步

因为调用可能失败（网络超时）。失败那次不该计入配额，
否则网络抖动会白白消耗额度，用户会遇到「明明没聊几句却没额度了」。

## 熔断、限流与失败降级语义

`LlmRunner` 按结构化 `LlmError` 分类处理，而不是把所有错误混成一句字符串直接兜底：

- **401/403（密钥/权限错）**：熔断模型调用（内存熔断标志），后续消息不再每条白等超时，`bot_status.llm_disabled_reason` 立即给出中文原因；保存新配置后可重置熔断重试。
- **429（限流）**：读取并尊重响应头 `Retry-After`。若建议等待很短（≤2 秒）可在取消令牌监督下原地等后重试 1 次；长等待直接记录冷却窗口并立即走降级（`fallback` 或保持沉默），冷却期内不再硬冲端点。
- **5xx / 网络超时 / 连接失败**：最多原地重试 1 次（短退避可被取消令牌立即打断）；仍失败则记录短冷却并走降级，把结构化 `failure`（种类 + 安全中文说明，绝不含 API key）写进 `decision` 事件，不再只把失败原因 `println!` 到无人看的后台终端。
- **上下文超长**：返回明确 `context_length` 失败类型，由上下文层缩小历史预算自动重组装重试 1 次，而不是拿同一超长 prompt 重复撞墙。
- **降级不等于吞错**：走到 `fallback` 时 `decision` 事件会带 `failure` 字段说明真实原因，不再让用户误以为「模型就是这么回复的」。

## 查看用量

engine 的 `status` 里带 `llm_quota`：

```json
"llm_quota": {
  "enabled": true,
  "calls_this_hour": 3,
  "hour_limit": 30,
  "calls_today": 12,
  "day_limit": 200,
  "cost_today": 0.03,
  "cost_limit": 5.0,
  "state_path": "...\\wxlink-llm-quota.json"
}
```

GUI 顶栏可以显示「今天 12/200 次 · 约 0.03 元」。

## 相关代码

| 文件 | 作用 |
|---|---|
| `crates/wxlink-state/src/quota.rs` | 全局配额门禁、按日/月滚动详细台账（按模型/用途/token/缓存命中率）与 `*_at` 路径注入接口 |
| `crates/wxlink-state/src/pricing.rs` | `ModelPrice` 单价解析（覆盖 > 内置参考 > 默认兜底）与缓存命中/未命中分开计费公式 |
| `crates/wxlink-ai/src/catalog.rs` | `/models` 与 `/user/balance` 的 HTTP GET 拉取、URL 规范化、错误中文分类与 api_key 脱敏 |
| `crates/wxlink-assistant/src/billing.rs` | 台账汇总快照、模型目录富化（参考价与视觉标签）、余额结果 JSON |
| `crates/wxlink-assistant/src/llm_runner.rs` | `LlmRunner`：按模型单价与计费模式记账、配额门禁与熔断 |
| `crates/wxlink-ai/src/model.rs` | `ChatModel` 接口、流式 `usage` 解析与结构化 `LlmError` |
| `crates/wxlink-assistant/src/llm_bridge.rs` | `[llm.quota]` 配置结构 |
| `crates/wxlink-engine/src/engine.rs` | status 里暴露用量 |

契约测试：`status_reports_llm_quota_usage`。
