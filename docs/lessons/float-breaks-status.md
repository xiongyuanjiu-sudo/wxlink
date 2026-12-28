# 一个字段的浮点数，让整个状态栏失效

> 这是 [试错记录索引](../LESSONS.md) 里的一条。

### 现象

顶栏所有状态灯同时变成最差状态：

```text
● engine 0.1.0 已连接    ● 微信未运行    ● 注入未就绪    ● bot 已停止    ● 限流关闭
```

但 `wxlink-ctl status` 打印出来一切正常：`wechat.running: true`、
`payload.ready: true`。界面上却完全不是这么回事。

### 怎么定位的

先怀疑环境（进程是不是没连上、engine 是不是挂了），全部排除。
加临时日志后发现 GUI 的 `state.status` 一直是 `None` —— 从来没被赋值过。

翻到界面底部日志区，真相在那里：

```text
状态数据解析失败: invalid type: floating point `340.8548572063446`, expected u64
```

### 根因

`rate_limit.last_send_ago_secs` 在 engine 侧是 f64（「340.85 秒前」），
GUI 的 DTO 里写的是 `Option<u64>`。

而 `StatusData` 是**整体解析**的：任何**一个**字段类型不对，
整个结构体反序列化失败，`status` 保持 `None`，
顶栏读 `status_or_default()` 拿到全默认值（running=false、ready=false）——
于是五盏灯全红。

### 为什么这个 bug 特别阴险

**它平时不出现。**

没发过消息时 `last_send_ago_secs` 是 `null`，
`Option<u64>` 能接受。一旦发过一条消息，它变成浮点数，立刻炸。

所以从启动到第一次发送之前，界面完全正常。开发者自己在干净环境跑一遍
是看不到这个 bug 的 —— 必须「用一阵子」才暴露。

这也解释了为什么它躲过了之前的检查：这个项目历史上踩过**同类的坑**
（`min_interval_secs` / `per_secs` 都是 f64），当时把它们
`round()` 成整数就收工了，**漏掉了这一个**。

### 修法（两侧都修）

**engine 侧**：按同样的规则转成整数

```rust
"last_send_ago_secs": rl_state["last_send_ago_secs"]
    .as_f64()
    .map(|v| v.round() as i64),
```

**GUI 侧**：协议边界上必须宽容，不能依赖 engine 一定发整数
（老版本 engine 还是浮点）

```rust
#[serde(deserialize_with = "opt_f64_from_number")]
pub last_send_ago_secs: Option<f64>,
```

只修一侧不够：engine 修了，新旧版本混跑时客户端还是会炸。

### 教训

**1. 整体解析的结构体，一个坏字段等于全盘失效。**

`StatusData` 这种「一个响应包一整个界面状态」的结构，任何字段
形状不对都会让界面失去全部信息。这种设计下，协议边界的宽容不是可选项。

**2. 修同类 bug 时要横向扫一遍。**

三年前踩过 f64 导致解析失败，当时只修了报错的那两个字段。
同一个响应里还有一个同类型的字段，没人管 —— 它在「没发过消息」的
状态下恰好是 null，所以测试和手动验证都通过了。

修完一个，把同一结构里的所有数值字段都过一遍。

**3. 状态灯全红时，先看日志再怀疑环境。**

五盏灯同时变红，第一反应是「服务挂了」。但那不符合任何真实故障模式：
真的连不上，`engine 已连接` 那盏也该是红的。它反而是绿的 ——
这个矛盾点就是线索：**如果连接是好的，为什么其他灯全红？**


---
