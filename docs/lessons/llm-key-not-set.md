# LLM 配了但没生效：引用了环境变量却没设置

## 现象

用户在 `bot-config.toml` 里配好了 LLM：

```toml
[llm]
enabled = true
base_url = "http://llm.example.invalid:3000/v1"
api_key = "${WXLINK_LLM_KEY}"
model = "deepseek-v4.1-flash"
```

界面配置编辑器显示「LLM 已启用」。用户发消息，收到的却是：

> 唔…这个我不太确定诶，你再说详细点？小鲸鱼帮你想想办法 🐳

—— **兜底回复**。一条两条还算正常（网络抖动会降级），
但**每一条都是兜底**就不对了。

## 根因

`WXLINK_LLM_KEY` 这个环境变量**从来没设置过**。

```text
配置里写 "${WXLINK_LLM_KEY}" 只是"引用"，不是"设置"
```

整条故障链：

```text
resolve_api_key()  ->  Err("环境变量 WXLINK_LLM_KEY 未设置")
      ↓
build_client()     ->  Err
      ↓
Responder::new()   ->  (None, false)      ← 静默降级
      ↓
decide()           ->  跳过 LLM 分支  ->  落到 fallback
```

`Responder::new` 当时只做了一件事：

```rust
Err(e) => {
    println!("⚠ LLM 未启用: {e}");
    println!("  （bot 仍会以纯规则模式运行）");
    (None, false)
}
```

## 为什么这个坑特别难查

**1. 警告打印在一个没人看的地方**

那两行 `println!` 输出到 stdout。而 engine 是用
`Start-Process -WindowStyle Hidden` 起的后台进程 ——
**根本没有控制台窗口**。用户永远看不到。

**2. 界面显示和真实现状矛盾**

配置编辑器里 `enabled = true` 明明白白。
用户看着这个配置，收到的却是兜底回复，
第一反应必然是「这个模型回复质量真差」。

**3. 兜底回复本身看起来很像"模型在说话"**

兜底文本是人设化的（"小鲸鱼帮你想想办法 🐳"），
和 LLM 生成的东西风格一致。用户分辨不出来。

**4. 它不报错、不崩溃、不影响其他功能**

所有状态灯都是绿的，所有计数都正常增长。**只有回复内容是错的。**

## 排查过程

1. `config_get` 看配置 → `"llm": {"configured": true, "enabled": true}` ✅
2. 直接测端点 `/v1/models` → key 有效，能列出 12 个模型 ✅
3. 直接测 `/chat/completions` → **HTTP 400**
   `{"error":{"message":"Non-stream chat request is currently not supported"}}`
4. 但代码里明明有 `"stream": true` —— 加上 `stream: true` 手测 → **HTTP 200** ✅
5. 那端点也没问题。**回到最开始**：检查环境变量

```powershell
[Environment]::GetEnvironmentVariable("WXLINK_LLM_KEY", "User")    # 空
[Environment]::GetEnvironmentVariable("WXLINK_LLM_KEY", "Machine") # 空
```

**从来没设过。**

第 3 步是个误导性线索：那个 400 是**因为我手测时没带 `stream: true`**，
不是代码的问题。差点就跑去改本来没问题的客户端实现。

> 教训：手写复现请求时，必须**完全照抄代码发的 payload**。
> 少一个字段，得到的就是另一个问题。

## 修法：三道防线

**1. 启动校验（拒绝启动）**

`BotConfig::validate()` 里检查：LLM 启用 + key 引用环境变量 + 变量不存在
→ 返回错误，**bot 起不来**。

宁可让用户看到明确的启动失败，也不要让它带着坏配置静默运行。

**2. 状态上报（界面能看见）**

`Responder` 留住失败原因，经 `BotRuntime` → `Engine::bot_status` → GUI：

```json
{ "llm_enabled": true, "llm_disabled_reason": null }
```

坏了的时候：

```json
{
  "llm_enabled": false,
  "llm_disabled_reason": "环境变量 WXLINK_LLM_KEY 未设置（llm.api_key 引用了它）"
}
```

顶栏据此显示红字警告 + 具体原因 + 「所有消息都会走兜底回复」。

**3. 独立验证开关**

`wxlink-bot --test-llm "问题"` 不碰微信、不等别人发消息，
直接跑一次完整链路并打印来源和耗时。

## 教训

**1. 「配置正确」和「配置生效」是两件事。**

`enabled = true` 只说明**用户想用它**，不说明**它真的能用**。
把「想用」和「能用」分成两个字段（`enabled` / `llm_enabled`），
界面才能把矛盾暴露出来。

**2. 静默降级必须留痕。**

"降级不崩溃"是对的 —— 网络抖动不该让 bot 沉默一整天。
但**降级了不告诉用户**是错的。降级路径必须产出一条
用户能看到的记录，否则它和「配置生效了但效果差」无法区分。

这个项目里同样的错误出现过两次：
监控只改状态不启线程、CLI 参数被静默丢弃。
**凡是"报告成功但实际降级"的路径，都要能被观测。**

**3. 后台进程的 stdout 等于黑洞。**

任何 `println!` 出来的警告，如果是给用户看的，
就必须走**状态上报**而不是打印。控制台只留给开发时调试。

**4. 手写复现请求时照抄 payload。**

差的那个 `stream: true` 让我差点去改本来没问题的客户端代码。
复现问题时，payload 要和代码**逐字节一致**。