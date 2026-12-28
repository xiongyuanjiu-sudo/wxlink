# 乐观回显：一条消息显示两次

> 这是 [试错记录索引](../LESSONS.md) 里的一条。

### 现象

在 GUI 里发一条消息，屏幕上出现**两条一模一样**的。实际数据库里只有一条。

### 根因

为了让「按下发送」有立刻的反馈（发送要 350~1300ms），本地会先插一条气泡：

```rust
// 先本地追加一条自己发的气泡，等 engine 回读时再被真实数据替换。
if !dry_run {
    self.state.bubbles.push(Bubble { message: msg, pending_self: true, .. });
}
```

注释写得很好 —— 「等 engine 回读时再被真实数据替换」。

**但没有替换逻辑。**

`on_message_event` 收到 engine 推来的真实消息时，直接 `push` 了一条新的。
于是：本地一条 + 真实一条 = 两条。

这是典型的「注释描述了意图，代码没实现意图」。注释本身反而让
review 时更容易放过它 —— 读起来像是已经处理了。

### 修法

给本地气泡打标记，收到真实事件时**认领并替换**而不是追加：

```rust
// 三个条件同时成立才算同一条
if msg.is_self && !msg.text.is_empty() {
    let idx = self.bubbles.iter().rposition(|b| {
        b.pending_self && b.message.is_self && b.message.text == msg.text
    });
    if let Some(i) = idx {
        let decision = self.bubbles[i].decision.clone();
        let show_header = self.bubbles[i].show_header;
        self.bubbles[i] = Bubble { message: msg, decision, show_header, side, pending_self: false };
        return;
    }
}
```

三个细节都是必需的：

- **必须同时 is_self** —— 否则对方发来一句相同的话，会被误认成自己的回显
- **必须按文本匹配** —— 只有文本完全相同才可能是同一条
- **替换时要保留 show_header / decision** —— 它们是分组逻辑算出来的，
  重新算会打乱已经排好的气泡

### 第二次复发：重读把 pending 标记吃掉了

上面那个修法上线后又复发了一次。原因是**认领逻辑依赖 `pending_self` 标记**，
而有一条路径会提前把标记清掉：

```text
0ms     点发送 -> 本地插一条 pending_self 气泡
300ms   发送成功
900ms   600ms 后的重读（Cmd::Read）回来
        -> bubbles 被【整体替换】成数据库里的真实消息
        -> pending_self 标记随之消失
1200ms  监视线程把同一条消息当事件推回来
        -> 没有 pending 可认领 -> append -> 两条
```

关键是 `Cmd::Read` 是**整体替换** `bubbles`：它把乐观气泡换成权威数据，
同时也抹掉了「这条我已经有了」这个信息。

**修法：用消息的真实身份去重，不依赖 pending 标记。**

```rust
if msg.id != 0 {
    let dup = self.bubbles.iter().any(|b| {
        b.message.id == msg.id
            && (b.message.db == msg.db
                || (msg.db.is_empty() && b.message.text == msg.text))
    });
    if dup { return; }
}
```

`(db, id)` 才是全局唯一标识 —— `local_id` 是**每个库各自从 1 开始**的，
所以必须带上 db 一起比。

**教训：乐观更新不能只靠「自己打的标记」来识别自己。**
标记会被别的代码路径清掉（这里是整表替换）。真正的唯一标识
（这里是从数据库来的 db+local_id）才是可靠的锚点。

### 为什么还会补一条「发送后重读」

`message` 事件来自 engine 的**监视线程**，而监视线程只在配置里
配了 targets 时才跑。用户可能没配监控，或者刚改完配置还没生效 ——
那时发出去的消息不会有事件推回来，本地那条就永远停在 pending 状态。

所以发送成功后标记「该重读」，延时 600ms 再读一次数据库。延时是因为
微信异步写 WAL，立刻读可能读不到刚发的那条，反而把本地气泡读空了。

### 教训

**1. 注释说「会怎样」的地方，去代码里确认它真的会怎样。**

`// 等 engine 回读时再被真实数据替换` 这句话读起来完全正确，
所以两次 code review 都没人去看「替换」的代码在哪 —— 它不在。

写注释时如果用了「之后会…」「然后由…处理」，最好顺手确认那个
「之后」的地方真的有对应代码。

**2. 乐观更新必须有对应的「确认」路径。**

本地先显示是正确做法（手感需要），但它天然产生一个重复风险：
真实数据回来时必须能**对上**本地那条。没有唯一键（比如 message id，
发送前拿不到），就只能靠内容匹配 —— 那就得把匹配条件写清楚、测到位。

三条测试分别守着：同文本能认领、异文本正常追加、对方消息不被误认领。
---
