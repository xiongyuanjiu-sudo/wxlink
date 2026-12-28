# 消息类型解析

> 原始统计来自 Weixin 4.1.15.56 的历史样本。下列离线兼容用例使用合成 XML，尚未逐版本实机验证。

## 离线消息格式兼容

| 消息 | 解析与展示 |
|---|---|
| 好友申请 `37` | 从 `fromnickname` 和 `content` 生成申请摘要，不复制申请凭据。 |
| 语音转写 | HTML 和 Markdown 展示已有 `detail.trans` 并保留换行。不会对音频执行语音识别。 |
| 音乐 `49:3` | 同时展示标题和描述，相同时只展示一次；引用沿用此摘要。 |
| 视频号 `49:51` | 摘要包含作者及最多 60 个描述字符，缺描述时使用应用标题，`detail.des` 保存完整描述。HTML 可展开全文。 |
| 文件 `49:6` | 优先使用附件原名。`file_size_bytes` 保存有效的声明字节数，缺失时不填；`file_ext` 缺失时从文件名推断。HTML 和 Markdown 附件链接显示本地副本大小，兼容 `ok_copied`。 |
| 收藏 `49:16` | 从 `favitem` 或 `recorditem` 读取条目，沿用 `collect` 和 `record_items_json`。未命名媒体按条目类型展示，格式和字节数随条目显示。 |
| 未识别 XML | 优先展示标题、描述或正文，最多 80 个字符，保留类型号和错误标记。 |
| 小程序与通知 | `21/33/36/53` 等保留原 `kind`，摘要展示来源名与标题。可识别同级 `appinfo`。 |
| 视频号直播 `63` | 从 `finderLive` 读取昵称，缺少标题和描述时使用直播描述。 |
| 视频号名片 `finder_card` | `finderNameCard` 或 `findernamecard` 中有昵称时显示昵称和签名。 |
| 公众号图文 `articles` | 按 `mmreader/category/item` 顺序收集有标题的文章。正文包含各篇标题，`detail.articles_json` 保存标题、摘要和链接。HTML 页面可展开图文、检索摘要，链接只在点击后打开。 |
| 群公告 `announcement` | 处理应用卡片的 `announcement` 以及 `roomannouncement`、`announcement` 系统通知中的正文。 |
| 群投票 `poll` | `vote` 下明确提供标题及非空 `option` 时，按原顺序展示选项，并保留 `detail.options_json`。 |
| 文本接龙 | 首行 `#接龙` 且有从 1 开始编号的条目时，`detail.chain_count` 记录连续编号的非空条数。保留 `text` 类型及原文；数字只反映文本结构。 |
| 小程序分类提示 | 来源名为“群投票”“微信投票”或“群接龙”“接龙管家”时，附加 `detail.card_category` 为 `poll` 或 `chain`。不推断投票结果或参与者。 |
| 系统通知 | 撤回优先取 `replacemsg`；多人模板按顺序展开成员昵称，保留未知占位符，不二次替换昵称中的模板字符。 |
| 转账、红包 | `124/17` 支持支付展示字段。`2000` 有非空 `wcpayinfo/feedesc` 时识别为 `funds`，`2001` 有收发标题时识别为 `redpacket`，否则沿用小程序分类。`detail.sub_type` 保留原编号。金额是原始展示文本，不能据此判断到账状态。 |
| 笔记与合并转发 | `20/24` 下可读的 `recorditem` 条目按笔记展开；`24` 无条目时仍按商品。`19` 和笔记共用 `record_items_json`，支持直接节点、CDATA 和转义 XML。 |
| 引用 | 文本保留原文；名片和位置可展示昵称及地点，文件可展示原名和大小，小程序可展示来源。只展开一层应用引用。 |
| 独立 XML 节点 | 兼容省略外层 `msg` 的 `appmsg`、图片、语音、视频、表情、位置。语音已有 `voicetrans` 的属性或子节点时，`detail.trans` 保留完整文本和内部空白。 |

这些变化对新解析的消息生效。已生成的归档继续使用快照中的 `kind`、`text` 和 `detail`，不会自动重写。摘要可能包含好友申请、金额和备注，分享导出前请检查。离线复测：`cmd /c "build.bat test --frozen -p wxlink-core --test message_variants"`。

## 一句话结论

`local_type` **不是枚举，是复合值**：低 32 位是消息类别，高 32 位是应用消息的子类型。

而且**群消息的内容前面带发送者前缀**，不剥掉会导致非文本消息整条解析失败。

这两点是本项目最容易搞错的地方，下面详述。

---

## 一、`local_type` 是复合值

### 现象

按老经验写 `match local_type { 1 => 文本, 3 => 图片, 49 => 应用消息 }`，
然后跑全库普查，发现**大部分消息的类型值是天文数字**：

```text
     类型值            条数        十六进制
          1        510968   0x00000000000001
         47        120400   0x0000000000002F
 244813135921    36519    0x00003900000031   <- 这是什么？
          3        35685    0x00000000000003
      10000        13708    0x00000000002710
 266287972401      5226    0x00003E00000031
```

### 解码

把大数拆成高低 32 位：

```text
244813135921 = (57 << 32) | 49
                    ^^^^      ^^
                  子类型    基础类型 49（应用消息）
```

普查里出现的**全部** 22 种大数，低 32 位都是 49：

```text
  4294967345  = (1 << 32)    | 49
 21474836529  = (5 << 32)    | 49   链接
 25769803825  = (6 << 32)    | 49   文件
 73014444081  = (17 << 32)   | 49   红包
 81604378673  = (19 << 32)   | 49   聊天记录
103079215153  = (24 << 32)   | 49   商品
141733920817  = (33 << 32)   | 49   小程序 H5
154618822705  = (36 << 32)   | 49   小程序视频
201863462961  = (47 << 32)   | 49   （未知，7 条）
214748364849  = (50 << 32)   | 49   （未知，1 条）
219043332145  = (51 << 32)   | 49   视频号
227633266737  = (53 << 32)   | 49   小程序通知
244813135921  = (57 << 32)   | 49   引用
266287972401  = (62 << 32)   | 49   拍一拍
270582939697  = (63 << 32)   | 49   直播
292057776177  = (68 << 32)   | 49   （未知，4 条）
317827579953  = (74 << 32)   | 49   （未知，3 条）
373662154801  = (87 << 32)   | 49   群邀请
395136991281  = (92 << 32)   | 49   表情包
532575944753  = (124 << 32)  | 49   转账
8589934592049 = (2000 << 32) | 49   小程序卡片
8594229559345 = (2001 << 32) | 49   小程序商店
```

### 为什么这是个大坑

老代码写 `if local_type == 49`，只看低 32 位。后果：

- **引用、链接、文件、小程序在 49 上面全部混成一类**，走同一个分支
- 反过来，写 `local_type == 244813135921` 的地方，
  只是「50 种子类型里的 1 种」，换成别的子类型就失效

正确做法是统一用 `msgtype::decode()`：

```rust
use wxlink_core::msgtype::decode;

let t = decode(244813135921);
assert_eq!(t.base, 49);   // 应用消息
assert_eq!(t.sub, 57);    // 引用
```

---

## 二、群消息的 sender 前缀

### 现象

实测 `message_3.db` 的 66 条非文本消息，**42 条**解压后是这样的：

```text
wxid_fixturepeer:
<?xml version="1.0"?>
<msg><img aeskey="9538b33c..." /></msg>
```

前两版解析器判断 `raw[0] != '<'` 就当「二进制」放弃了 ——
结果**群聊里的图片、表情、链接全部解析失败**。

### 为什么会这样

群聊消息存在**按群分表**的 `Msg_<md5(群id)>` 里，一张表里混着多个成员的消息。
微信为了不做额外查表，把发送者直接写在内容最前面。

### 剥离规则

判据**故意收得很紧**（放宽会误伤普通聊天内容）：

1. 冒号前是合法 id 字符（字母数字 `_ - @ .`）
2. 必须以 `wxid_` / `gh_` 开头，或 `@chatroom` 结尾，或等于 `weixin` / `filehelper`
3. 严格版（非文本）：冒号后跳过空白**必须紧跟 `<`**
4. 宽松版（文本）：冒号后跳过**一个**空白即可

两个版本的差别在文本消息：文本冒号后是正文，可能是任何字符。

### 实测效果

剥离前 42/66 带前缀、剥离后 **0 条**非 XML —— 说明剥离完整。

```text
剥离前: [1794272017] 我: wxid_fixturesender:
                              再小不就是手机了吗[呲牙]
剥离后: [1794272017] 林: 再小不就是手机了吗[呲牙]
```

---

### 文本消息**也**可能是 zstd 压缩的

**2026-11-11 用户报：bot 在群里发出乱码。**

开头长这样：`(�/� |E�\r你是觉得帅那就帅…`

#### 根因

`(\ufffd/\ufffd ` 就是 zstd 魔数 `28 B5 2F FD` 被 **UTF-8 lossy 解码**的结果：

```text
28        -> "("
B5        -> U+FFFD（非法 UTF-8 起始字节）
2F        -> "/"
FD        -> U+FFFD
```

微信的 WCDB 会把**较长的文本**压缩后存进同一列 `message_content`，
此时列类型从 `text` 变成 `blob`、内容是 zstd 流。

而旧代码有两处假设「`local_type==1` 就是明文」：

| 位置 | 假设 | 后果 |
|---|---|---|
| `service.rs` / `watch.rs` 的 SQL | `CASE WHEN local_type=1 THEN message_content` | 裸取 BLOB，`from_utf8_lossy` 出乱码 |
| `parse.rs` | `if local_type == 1 { 直接 UTF-8 解码 }` | 不做 zstd 解压 |

#### 实测数据

```text
Msg_1ee0ef8b…（NIK1major）   443 条文本消息，31 条 blob 型
Msg_8902cb9e…（示例群） 419 条文本消息，22 条 blob 型
Msg_95f5afad…（小蚕惠生活）    373 条文本消息， 9 条 blob 型
```

抽查解压后全部正常（图片/表情/引用/长文本都有）。

#### 修法

1. SQL 统一 `hex(m.message_content)` —— 不再按 `local_type` 分叉
2. `service.rs` / `watch.rs` 统一 `hex_to_bytes`
3. `parse.rs` 的文本分支先试 `decompress_if_zstd`，再剥群前缀
   （顺序不能反：压缩流里找不到可读前缀）

判据用 **zstd 魔数**而不是「SQL 里那列是 blob 还是 text」——
上层已经把字节统一取成 hex，到 parse 这层只有字节、没有列类型。

#### 已经损坏的旧消息修不回来

有一部分旧消息在库里**就是 `text` 型且含 U+FFFD**（信息已丢）。
这些是当年我们写坏的（发送时把二进制当文本写进去），
`decompress_if_zstd` 救不回来。

两道兜底：

| 层 | 做法 |
|---|---|
| 上下文 | `is_readable()` 见下 |
| 输出 | `clean_reply()` 见下 |

`is_readable` 的两条判据（缺一不可）：

| 情况 | 处理 | 为什么 |
|---|---|---|
| 不可读字符 >30% | 拒绝 | 整条都是乱码 |
| **前 2 个字符是乱码/控制符** | 拒绝 | 二进制残渣一定从第 0 字节开始 |

第二条是 2026-11-11 补的。实测那些坏消息乱码只占 4%~20%，
**过得了 30% 那道闸**，但它们开头就是 `(\u{FFFD}/\u{FFFD} ` ——
zstd 魔数被 lossy 解码的残渣。喂给模型它会模仿这个形态。

判据只看前 2 个字符而不是前 6 个：正常句子也可能中间夹乱码，
放宽会把 `你好\u{FFFD}呀…` 这种内容误杀。

`clean_reply` 的三条规则（每条都是实测调出来的）：

| 情况 | 处理 | 为什么 |
|---|---|---|
| 整行乱码占 >25% | 整行丢 | 剥不干净，剩下的全是残渣 |
| 行首前 2 个字符是乱码/控制符 | 整行丢 | 二进制残渣一定从最前面开始（zstd 魔数就在第 0 字节）|
| 中间夹个别乱码 | 剥掉字符，内容保留 | `你好\u{FFFD}呀` -> `你好呀` |

**为什么行首判据是前 2 个字符而不是前 6 个**：实测正常句子也可能
中间夹一个乱码（`你好\u{FFFD}呀 今天聊聊什么`），放宽会把那种内容
整行误杀。而二进制残渣一定从最前面开始，2 个字符够区分。

---

## 三、群成员昵称

剥出 wxid 后还要换成昵称，否则显示 `wxid_demomember3: 这的话...`，没人看得懂。

### 数据结构（实测）

```text
contact.db
  contact(id INTEGER PRIMARY KEY, username TEXT, nick_name TEXT, remark TEXT, ...)
  chat_room(id INTEGER PRIMARY KEY, username TEXT, owner TEXT, ext_buffer BLOB)
  chatroom_member(room_id INTEGER, member_id INTEGER)
```

关键对应关系：

- `chat_room.id` = 群的内部 id（`90000000003@chatroom` -> `6367`）
- **`chatroom_member.member_id` 直接就是 `contact.id`**（实测对齐）

### 踩过的坑

一开始以为要走 `name2id`：

```sql
-- 全部失败
SELECT rowid, user_name FROM name2id WHERE rowid IN (...)
SELECT n.user_name FROM name2id n LIMIT 3
```

原因：`name2id` 是 `username TEXT PRIMARY KEY`，
**没有可用的 rowid 别名**，也不能起表别名。

正确写法直接用 `contact.id`：

```sql
SELECT c.username, c.nick_name, c.remark
FROM chatroom_member cm
JOIN contact c ON c.id = cm.member_id
WHERE cm.room_id = 6367
```

### 显示名优先级

`备注` > `昵称` > `wxid` 本身。

---

## 四、系统消息

根节点直接是 `<sysmsg>`，**不是 `<msg>`**。
按子节点找 emoji/img/appmsg 全找不到，掉进「未知结构」分支。

### 两类结构

```xml
<!-- 简单型：文本直接给 -->
<sysmsg type="revokemsg">
  <revokemsg><content>"天行健" 撤回了一条消息</content></revokemsg>
</sysmsg>

<!-- 模板型：文本由 template + 参数拼出来 -->
<sysmsg type="sysmsgtemplate"><sysmsgtemplate>
  <content_template>
    <plain></plain>
    <template><![CDATA["$username$"邀请"$names$"加入了群聊]]></template>
    <link_list>
      <link name="username"><memberlist><member>
        <nickname><![CDATA[6]]></nickname>
      </member></memberlist></link>
    </link_list>
  </content_template>
</sysmsgtemplate></sysmsg>
```

模板型要**用 link_list 的参数替换占位符**才能得到「"6"邀请"好困"加入了群聊」。

优先用 `<plain>`（微信预拼好的），没有再自己拼。

---

## 五、实测覆盖率

`wxlink selftest` 对已打开的库全量解析（微信后来打开了更多库，样本涨到 6253 条）：

```text
=== 解析结果分布（6253 条真实消息）===
  text                    4475  ( 71.6%)
  emoji                    403  (  6.4%)
  image                    353  (  5.6%)
  quote                    166  (  2.7%)
  system                   162  (  2.6%)
  file                     161  (  2.6%)
  link                     157  (  2.5%)
  mail                      96  (  1.5%)
  miniprogram_h5            69  (  1.1%)
  revoke                    46  (  0.7%)
  pat                       32  (  0.5%)
  miniprogram_card          27  (  0.4%)
  chat_record               22  (  0.4%)
  voip                      21  (  0.3%)
  video                     14  (  0.2%)
  voice                     13  (  0.2%)
  finder_feed               11  (  0.2%)
  miniprogram_notice         6  (  0.1%)
  miniprogram_shop           6  (  0.1%)
  card                       5  (  0.1%)
  location                   5  (  0.1%)
  group_invite               1  (  0.0%)
  miniprogram_video          1  (  0.0%)

没有解析失败。
```

每种的摘要都是人话：

```text
card               [名片] 示例名片³
chat_record        [聊天记录] 群聊的聊天记录 (13 条)
emoji              [动画表情 92.8KB]
file               [文件] DB课程设计PPT.pptx 775.3KB
finder_feed        [视频号] 升学规划王教授: 元旦放假期间...
image              [图片 73.3KB]
link               [链接] 示例文章标题 - 示例来源
location           [位置 广东省深圳市坪山区马峦街道...]
mail               [邮件] 浔阳: 浔阳 卡密购买提醒
miniprogram_card   [小程序] 微信转账
miniprogram_h5     [小程序] @你，点一点，一券赠知己！
miniprogram_notice [小程序通知] #接龙
pat                [拍一拍] 我拍了拍 "yslzlj" 说我亲爱的爷爷你好
quote              [引用 yslzlj] OK
revoke             "yslzlj" 撤回了一条消息
system             你已添加了喵禾X，以上是打招呼的消息。
text               好滴好滴，谢谢奶奶
video              [视频 8"]
voice              [语音 7"]
voip               [通话] 对方无应答
```

---

## 五之二、几个容易漏的分支

### 名片：信息在**根节点属性**上

```xml
<?xml version="1.0"?>
<msg bigheadimgurl="http://x/0" nickname="示例名片³" username="wxid_card" alias="toolman"/>
```

不在任何子节点里。按子节点找的解析器必然失败。

### 通话记录：容器名不固定

```xml
<voipmsg type="VoIPBubbleMsg"><VoIPBubbleMsg>
  <msg><![CDATA[对方无应答]]></msg>
  <msg_type>100</msg_type>
</VoIPBubbleMsg></voipmsg>
```

可读文本在内层 `<msg>` 的 CDATA 里，但外层容器名不一定是 `VoIPBubbleMsg`，
所以用深搜找而不是固定路径。

### 纯文本的系统提示

```text
你已添加了喵禾X，以上是打招呼的消息。
```

**不是 XML**。一开始一律当二进制处理，显示成 `[system 55 字节]` ——
明明内容就是一句人话。

现在先判断是不是可打印文本，是就直接用。

---

## 六、工具

### `wxlink types`

普查库里有哪些类型。**写解析器之前必须先跑这个**，
不然会按记忆里的类型表写出一堆永远走不到的分支。

```powershell
wxlink types            # 概览
wxlink types --all      # 全部原始类型值
wxlink types --sample   # 附未覆盖类型的样本内容
```

注意会提示哪些库**没有被微信打开** —— 那些库读不了（SQLCipher 加密），
普查只能覆盖已打开的库。

### `wxlink selftest`

用真实消息验证解析器覆盖率。输出每种 kind 的条数 + 一句摘要 + 失败样本。

```powershell
wxlink selftest         # 默认每种取 3000 条
wxlink selftest 100     # 每种取 100 条，快
```

**这是防止「解析器写得很漂亮但真实数据全走未知分支」的唯一手段。**

---

## 七、还没覆盖的类型

历史样本中 `wxlink selftest` 曾报告「没有解析失败」。该结果只代表当时的样本，通用摘要也可能算作解析成功。

之前记录过 5 个未知类型（raw=35、201863462961、292057776177、317827579953、214748364849），
后来微信打开更多库后都拿到了样本，确认是：

- `raw=35` → QQ 邮箱推送（`pushmail`），已实现
- 其余 4 个 → 已按子类型归入对应分支

剩下的 `app:57`（1 条）是个例外：`local_type` 标了子类型 57，
但 XML 里没有 `refermsg`。当前保留引用占位摘要。

---

## 八、代码位置

| 文件 | 职责 |
|---|---|
| `crates/wxlink-message/src/msgtype.rs` | 复合 local_type 解码 |
| `crates/wxlink-message/src/parse.rs` | 内容解析（zstd + 群前缀 + XML）|
| `crates/wxlink-message/src/parse/cards.rs` | 卡片摘要、支付类型区分与引用预览 |
| `crates/wxlink-message/src/group.rs` | 从给定字节解析群成员昵称 |
| `crates/wxlink-core/src/group.rs` | 调用宿主服务查找群成员 |
| `crates/wxlink-core/src/census.rs` | 类型普查 / 采样 / 未打开库检测 |
| `crates/wxlink-message/src/xml.rs` | 极简 XML DOM |

测试：

- `msgtype.rs` 内置 6 个单测（含全部 22 种复合值）
- `crates/wxlink-message/tests/parse_test.rs` 历史样本、异常输入与解析器变异冒烟测试
- `crates/wxlink-core/tests/message_variants.rs` 合成消息与笔记导出测试

---

## 九、给后续维护者的话

1. **不要按记忆里的微信类型表写解析器** —— 先跑 `wxlink types`
2. **新增类型分支后必须跑 `wxlink selftest`** —— 看真实数据有没有走进去
3. **`local_type` 永远先 `decode()`** —— 不要直接比较原始值
4. **群前缀剥离的判据不要放宽** —— 会误伤普通文本
5. **未打开的库读不了** —— 这是 SQLCipher 的设计，不是 bug
