# 离线扩展库：朋友圈、收藏夹、通讯录/好友、群成员与撤回归档

> 结论先说：`wxlink-vault` 直接读取 [数据库备份](BACKUP.md) 解出的明文 SQLite（或已摆好相对路径的明文 `.db` 目录），
> 补齐五类离线非聊天数据：朋友圈 `sns/sns.db`（含 ISAAC-64 本地媒体解密）、收藏夹
> `favorite/favorite.db`、群成员目录 `contact/contact.db`、通讯录/好友/分类目录 `contact/contact.db`（含 `stranger` 表）与离线撤回归档。`wxlink vault`
> 提供命令行，MCP 提供五个只读工具 `wx_vault_*`；全程不启动微信或 engine。
> 另有 4 个需要 engine 在线但同样零注入的实时只读工具 `wx_contacts` / `wx_moments` / `wx_favorites` / `wx_group_members`，
> 读 engine 实时解密快照（固定走 `readonly_snapshot`），不要求先备份，见 [MCP 服务器](MCP.md)。
>
> **crate 内另一个纯文件模块（M21）**：`wxlink_vault::repository` 管的是备份仓库本身的内容寻址文件保全与清理（媒体原字节 `media/`、`media-manifest.json`、`prune` 预览/执行和共享 `.run.lock`），供 CLI `dbbackup media/restore-media/prune`（含纯离线 CLI）和 GUI“数据与备份”直接调用。它**不新增 MCP 工具、不读取微信进程**，与上面的朋友圈/收藏等 `wx_vault_*` 读取接口相互独立；媒体明细文件名和源路径也不会进入 `doctor` 报告。详见[数据库备份](BACKUP.md#附件媒体文件保全与仓库清理m21)。

## 边界

这是纯离线读取层，不取密钥、不联网、不修改 `dbbackup` 的原始对象：

```text
dbbackup 仓库（manifest.json + latest 指向的明文对象）或明文 .db 快照目录
        ├─ sns/sns.db ─────────→ 朋友圈时间线 + 分享/位置/媒体元数据 / 本地缓存解密
        ├─ favorite/favorite.db → 收藏夹条目、标签、文件/位置/链接（contact.db 可选降级）
        ├─ contact/contact.db ─┬→ 群成员目录（chat_room + chatroom_member，按 contact.id 关联）
        │                      └→ 通讯录/好友分类目录（contact 的 7 类 kind + stranger 表）
        └─ message/message_*.db ┐
                                 ├─ wxlink vault recall-sync → recall.sqlite → MCP wx_vault_recalls
              contact.db ───────┘
```

`dbbackup` 负责保底 26 个当前可打开的库。上层语义解析覆盖朋友圈、收藏夹、群成员、通讯录分类与撤回归档；`emoticon.db`、
`bizchat.db`、`hardlink.db`、`weclaw.db` 等其余库仍原样保存在仓库里，暂未提供专门语义解析或
MCP 工具，不能把“对象已备份”等同于“所有非聊天库都已解析”。`message_revoke.db` 仍属于
备份时的 7 个未打开库之一，本项目的撤回归档不依赖它，而是从消息快照与撤回提示推导。

## 数据来源与路径

`Vault::open` 接受三种路径：

1. `dbbackup` 仓库目录（内有 `manifest.json` 与 `objects/`）；
2. 仓库里的 `manifest.json` 文件；
3. 由 `wxlink decrypt` / `wxlink dbbackup restore` 还原后按相对路径摆好的明文 `.db` 目录（或任意含
   `sns/sns.db`、`contact/contact.db` 等文件的明文快照目录）。注意 `decrypt` 和 `dbbackup restore`
   本身产出的是单个 `.db` 文件，不是一个自动建好的目录结构。

备份仓库直接按清单的 `latest.sha256` 找 `objects/<sha>.db`，不重算整库哈希、不读历史版本；
如果清单记录了某个库但对象缺失，报 `vault_unavailable`。明文目录同时接受
`sns/sns.db`、`contact/contact.db` 这类子目录结构与顶层 `sns.db`、`contact.db`，跳过符号链接。

MCP 路径优先级：

- 扩展库工具：`vault_path` → `WXLINK_VAULT` → `<WxLink 数据目录>/backups/wechat-db`（默认离线目录）；
- 撤回归档查询：`archive_path` → `WXLINK_RECALL_ARCHIVE` → WxLink 数据目录下 `catalog/recalls.sqlite`。
- CLI `wxlink vault` 的各子命令与现有命令一致，显式要求传 `--vault`（或先使用帮助查看用法）。

**默认目录与 `dbbackup run` 的关系**：`dbbackup run` 需要显式 `--out` 指向上述 `<WxLink 数据目录>/backups/wechat-db`
才会落进 MCP 默认离线目录；若你执行的是 `wxlink dbbackup run --out D:\WxBackup`，备份结果就在 `D:\WxBackup`，
MCP 省略 `vault_path` 时默认找不到它——此时要么给 MCP 传 `vault_path` / 给 CLI 传 `--vault` 指向 `D:\WxBackup`，
要么设置环境变量 `WXLINK_VAULT=D:\WxBackup`。

**`latest` 不等于实时**：若某次 `dbbackup` 某个库结果为 `no_key` 或 `error`，仓库不会更新该库的 `latest`，而是保留
旧的 `latest` 对象。Vault 只读 `manifest.json` 里 `latest` 指向的那份快照，不自动重解密、也不保证反映微信当前状态。
需要当前最新数据时，请用 engine 在线的实时工具 `wx_contacts` / `wx_moments` / `wx_favorites` / `wx_group_members`（同样零注入）。

只读连接加 `query_only=ON`；没有 `-wal` 时使用 SQLite `immutable=1` 只读 URI，避免打开时
补建 `-shm/-wal`。不存在的路径返回错误，不会创建空库或空目录。

## 命令行

```powershell
# 看仓库里有哪些库（只读清单，不解密）
wxlink vault list-dbs --vault D:\WxBackup

# 朋友圈：全部/按作者/关键字/时间，默认从新到旧
wxlink vault moments --vault D:\WxBackup --user "Alice" --days 30 --limit 20
wxlink vault moments --vault D:\WxBackup --query "咖啡" --after 2025-01-01 --json

# 收藏夹：类型名或数字、标签、关键字
wxlink vault favorites --vault D:\WxBackup --type file --query "报销"
wxlink vault favorites --vault D:\WxBackup --type 5 --tag work --json

# 通讯录/好友：默认 --kind friend 只列真实好友（排除 local_type=3 群缓存）
wxlink vault contacts --vault D:\WxBackup --kind friend --query "张" --limit 50
# 先按群名找群 wxid（解决 group-members 需要知道目标群的问题），支持 --json
wxlink vault contacts --vault D:\WxBackup --kind group --query "技术" --json

# 群成员目录；group 可传群 wxid，也可传唯一精确群名/备注（有同名群时先用上面的 contacts 查 wxid）
wxlink vault group-members --vault D:\WxBackup --group "12345678@chatroom" --limit 100
wxlink vault group-members --vault D:\WxBackup --group "技术交流群" --limit 100

# 只解密调用方给出的本地媒体缓存；不联网补拉，不覆盖已有输出
wxlink vault decrypt-moment --vault D:\WxBackup --tid 8001 `
  --input D:\cache\sns-encrypted.bin --output D:\out\moment.jpg

# 对消息快照做一次撤回归档扫描；之后可按时间/会话/信号查询
wxlink vault recall-sync --vault D:\WxBackup --archive D:\WxCatalog\recalls.sqlite
wxlink vault recalls --archive D:\WxCatalog\recalls.sqlite --source tip --days 7
```

列表命令都支持 `--limit` / `--offset`（`list-dbs` 等无分页语义的除外）；时间参数支持 Unix 秒、`YYYY-MM-DD`、
`YYYY-MM-DD HH:MM:SS`（两端包含）。`--days N` 与 `--after` 同时给出时取更近的下界。
默认值/上限：朋友圈 20/200，收藏夹 20/500，群成员 100/1000，通讯录/好友 **50/500**，撤回查询 50/500。
通讯录 `vault contacts` 在 CLI 与 MCP 层都**严格校验** `--limit` / `limit` 必须 `1..=500`（显式给 `0`、负数、非整数或 `>500`
直接报错并非零退出 / JSON-RPC `-32602`），`--offset` 必须 `>=0`；`--kind` 只接受下述 8 个值（大小写不敏感、首尾 trim），
非法值报中文错误并非零退出。`vault contacts --json` 输出单个 JSON 对象（`ok`、`read_only`、`vault_path`、`mode`、`kind`、
`query`、`total`、`returned`、`limit`、`offset`、`has_more`、`contacts`）；不加 `--json` 时先打印命中/本页摘要，再逐项打印
显示名、分类、username 及非空的 alias/备注/昵称摘要（群项有 `member_count` 时附成员数），`has_more` 时提示用 `--offset` 翻页。

## 各能力语义

### 朋友圈

- 只读 `SnsTimeLine(tid, user_name, content)`，解析 `TimelineObject` 里的 id、username、
  createTime、contentDesc、location、`ContentObject/mediaList/media`、`<type>` 与分享字段，
  以及 `LocalExtraInfo.nickname`。离线 `wx_vault_moments` 与实时 `wx_moments`（读实时 `sns.db`）语义一致。
- 帖子模型在原有字段外新增 `content_type`、`share_title`、`share_desc`、`share_url`、`is_top`、`private`；
  `location` 含 `name`/`address`；`MomentMediaView` 新增 `title`，并支持从 `<mediaType>` 推断类型、从
  `<thumbUrl>` 回退缩略图地址。分享链接保留公众号文章参数（如 `__biz`、`mid`），便于打开原文。
- 排序：`create_time` 从新到旧（`create_time DESC, tid DESC`），同秒按 tid 从大到小（`tid` 为有符号 i64，可能为负）。
  `query` 匹配正文、`share_title`、`share_desc`、`share_url`、昵称与 wxid 的子串（不区分大小写），`user` 是
  wxid 或昵称的精确匹配；`after_time`/`before_time` 按 `createTime` 两端包含，`days` 取最近 N 天（与 `after_time` 取更近下界）。
- 公开返回的媒体只含 id、kind、md5、title、脱敏 URL 与缩略图 URL 等元数据；`token`、`key`、`enc_key` 和原始 XML
  不返回。CDN 域名的签名查询参数去除，其余 URL 去掉 `token/key/secret/ticket/auth/sig/chksm`
  类参数和 fragment（文章参数保留）。
- 采用**严格 XML 解析**：XML 截断、标签错配、尾部垃圾、其它格式损坏、缺 `TimelineObject` 或 `createTime`
  非整数的行一律跳过并计入 `skipped_malformed`，不会把解析到一半的“半条”当成正常帖子返回。

### 朋友圈媒体解密（ISAAC-64）

- 算法是 Bob Jenkins 的公共领域 ISAAC-64：以 `key` 十进制字符串为单个 64 位种子，初始化
  两轮，每轮取 256 字池的逆序输出，按大端字节与数据异或。实现只处理本地字节，不打印种子。
- 图片加密整个载荷；视频只加密前 `128 KiB`，尾部原样保留。`decrypt-moment` 从所选帖子的
  媒体 `key` 取种子（缺失时回退到帖子的 `enc_key`），根据媒体的 type 判断是否视频；输入本身
  已是已知明文格式时不解密，只原样写出并标注 `decrypted=false`。
- 默认取第一个 image/video 媒体，也可用 `--media-id` 选定。输入必须是普通文件、非符号链接、
  1 字节到 512 MiB；输出必须不存在（拒绝覆盖）。解密后仍无法识别为已知图片/视频时报错且
  不写输出。**不自动联网下载朋友圈媒体**；需要用户先把加密缓存保存成本地文件。
- 测试用种子 0、1、9000000000000000001 的前 32 字节与独立参考实现一致；覆盖往返、视频尾部
  不变和常见 JPEG/PNG/GIF/WebP/HEIC/MP4 魔数探测。

### 收藏夹

- 读 `fav_db_item`（按列名适配），按 `update_time DESC, local_id DESC` 排序。离线 `wx_vault_favorites` 与
  实时 `wx_favorites`（读实时 `favorite.db`）语义一致。
- **必需列校验**：`local_id`、`type`、`update_time`、`content` 四列缺一不可，缺失时报 schema 错误
  （库层 `VaultError::Schema`；离线 MCP 映射 `vault_schema_invalid`，实时 engine 映射 `schema_invalid`）。
- **联系人降级与 `contacts_available`**：`FavoritesPage` 新增 `contacts_available: bool`——`contact.db` 可读且成功解析
  联系人为 `true`；`contact.db` 暂时无法读取/解密或不可用时降级为 `false`，条目仍正常返回、发送人显示名退回 wxid，
  而不是让整个收藏查询失败。离线 MCP 响应顶层也带 `contacts_available`。
- XML 解析 title/desc/link/srcdisplayname/fromusr/realchatname/msgid/datafmt/fullsize/
  duration/fullmd5/locitem、`stream_weburl` 及 `datalist/dataitem`；支持 `wxid:` 前缀后再接 `<favitem>`。
  `source`（来源名）在 `srcdisplayname` 为空时回退用 `datasrcname`；`url` 优先取 `<link>`，无 `<link>` 时取
  `stream_weburl`——`stream_weburl` 保留普通分页/文章参数（不整串剥 query），但会剥掉 `token/key/auth` 等敏感参数与签名参数。
- 标签来自 `fav_tag_db_item` + `fav_bind_tag_db_item`（按 local id 或 server id 关联），再合并
  XML `<taglist><tag>`，去重。`fromusr` / `realchatname` 用 `contact.db` 的备注 > 昵称 > alias
  还原显示名（`from_name`），缺联系人或降级时退回 wxid（`from_user` 保留原 wxid）。
- 收藏类型 1/2/3/4/5/6/7/8/14/16/17/18/19 对应 text/image/voice/video/link/location/
  music/file/chat_log/app_msg/chat_record/note/miniprogram；其他数字显示为 `type_<N>`。`type` 参数接受这些名字（不区分大小写）或整数。
- 返回的 `url` 去掉签名/密钥参数（含 `chksm`、`token`、`key` 等）与 fragment；`mp.weixin.qq.com` 公众号文章页保留
  `__biz`/`mid`/`idx` 等文章定位参数（其他 `qq.com` 媒体域仍按 CDN 规则去 query）；`cdn_datakey`、
  `cdn_thumbkey` 与原始 XML 绝不外传。**严格 XML 解析**：截断或标签错配的 XML 使条目 `parse_error=true`
  （保留本地 id/时间与基础字段）；带 BOM 或非冒号乱前缀的**疑似 XML** 绝不把原始 XML 或其中的 `cdn_datakey`
  泄进 `description`/`text`——这类回退只标 `parse_error=true` 且不留原始文本；只有完全不含 `<` 的纯无标签文本才允许回退到 `description`。

### 群成员目录

- 要求 `contact.db` 同时有 `chat_room` 与 `chatroom_member`（离线 `wx_vault_group_members` 与实时 `wx_group_members` 规则一致）。
- `group` 可传群 wxid（精确匹配 `chat_room.username`）或**唯一精确匹配**的群名/备注（精确匹配 `contact.nick_name`
  或 `contact.remark`，trim 后非空）。若命中多个不同群，返回参数/歧义错误（库层 `VaultError::InvalidArgument`，
  CLI 非零退出并提示改用群 wxid；实时 engine 报 `bad_params`；离线 MCP 为 `isError=true`、`code="vault_query_failed"`）；
  找不到群返回 NotFound（离线 MCP 映射 `group_not_found`，实时 engine 报 `group_not_found`），不会用空列表冒充成功。
  返回 `GroupMembersView.group` 是解析出的真实群 wxid（即使输入的是群名）。
- 成员按 `chatroom_member.rowid` 排序；成员 `username` **只按 `contact.id = member_id` 关联**（不再使用 `name2id.rowid`
  交叉还原，避免 rowid 偏移错配到别的 wxid），并读取该联系人的 `nick_name`/`remark`/`alias`。`GroupMemberView`
  新增 `group_nick: String`（群内昵称，快照/成员信息提供时填入，否则为空串）。
- `display_name` 优先级为 **备注 > 群昵称 > 昵称 > alias > wxid > member_id**；owner 是 `chat_room.owner`，
  对应成员标 `is_owner=true`。
- `username` 为空（未解析出 wxid）的成员仍保留 `member_id`（`display_name` 回退到 id 字符串），并全部计入
  `unresolved_count`。本工具不刷新微信群目录，也不保证与当前在线成员一致，只反映快照内容。

### 通讯录与好友目录

- 读 `contact/contact.db`（或顶层 `contact.db`）的 `contact` 表与独立的 `stranger` 表；离线 `wx_vault_contacts` /
  `wxlink vault contacts` 与实时 `wx_contacts`（engine 零注入快照）共享 `query_contacts` 分类与排序语义。
- **为什么默认只列真实好友**：`contact` 表里 `local_type=3` 的行主要是非好友群成员缓存，数量常有数千，并不是你的好友；
  已删除联系人（`delete_flag != 0`）或 `flag` 不含好友标记位（`flag & 1 == 0`）的 `local_type=1` 行也不是当前好友。
  因此 `kind="friend"` 的严格判据是：`local_type = 1` 且 `flag & 1 != 0` 且 `delete_flag = 0`，并排除群（`@chatroom`）、
  公众号（`gh_`）、企业微信/openim（`@openim`）。其中 `local_type=3` 是非好友群成员缓存、以及 `flag`/`delete_flag`
  分布含义，均为**微信 4.2.1.57 真机实测结论**。
- `kind` 共 8 个合法值（大小写不敏感、trim 后规范化；非法值在 CLI/MCP 层直接报参数错）：

| `kind` | 含义与筛选范围 |
|---|---|
| `friend`（默认） | 真实个人好友：`local_type=1`、`flag&1!=0`、`delete_flag=0`，非群/公众号/openim |
| `group` | 群聊（`username` 以 `@chatroom` 结尾），带 `owner` / `member_count` 等群信息 |
| `official` | 公众号（`username` 以 `gh_` 开头） |
| `openim` | 企业微信 / openim 联系人（`@openim`） |
| `stranger` | `stranger` 表中的陌生人行（`category="stranger"`、`source_table="stranger"`） |
| `cached` | `contact` 表中 `local_type=3` 的非好友群成员缓存 |
| `other` | 其余未分类的 `contact` 行（例如 `local_type=0` 或不符合上述类别的行） |
| `all` | `contact` 全部 + `stranger` 表去重合并；每行都带明确的 `category` 标明归属 |

- 返回模型 `ContactsPage` 含 `contacts`、`total`（过滤后、分页前总数）、`returned`（本页条数，由列表长度得出）、
  `limit`、`offset`、`has_more`、`kind`（规范化后的 kind）；每个 `ContactView` 字段为：`id`、`username`、`alias`、
  `nick_name`、`remark`、`display_name`、`local_type`、`flag`、`verify_flag`、`delete_flag`、`category`、`is_friend`、
  `is_group`、`in_chatroom`、`owner`、`member_count`（可空整数，群项有成员统计时有值）、`source_table`（`"contact"` 或 `"stranger"`）。
- **id 命名空间**：`source_table="stranger"` 行的 `id` 来自 `stranger` 表主键，与 `contact.id` **不是同一个命名空间**，
  不能跨表把两个 `id` 当成同一个联系人或拿去和 `chatroom_member.member_id` 混用；跨类别合并结果请用 `source_table + username` 或 `username` 标识。
- `query` 对 `display_name`（显示名）、`nick_name`（昵称）、`remark`（备注）、`alias` 和 `username`（wxid）做不区分大小写的
  子串匹配，不是正则或分词搜索。排序固定为 `display_name` 不区分大小写升序，相同再按 `username` 升序；`limit`/`offset`
  在此排序结果上分页，`has_more = offset + returned < total`。`limit` 默认 50，库层对 `0` 回落默认 50 并上限 clamp 到 500，
  但 CLI 与 MCP 入口已提前严格拒绝 `limit<1` 或 `>500`。

### 撤回归档

- `recall-sync` 扫描所有明文 `message/message_<N>.db`（或顶层 `message_N.db`）的 `Msg_*` 表，
  用 `contact.db` 把 `Msg_<md5>` 反查回会话 wxid，用分片自己的 `Name2Id` 和消息解析器还原
  发送人/正文。只对 `server_id>0` 的非系统消息建立基线，无法稳定标识的消息不参与差集。
- 信号 1（`source=tip`）：识别 `local_type=10002`、`revokemsg` XML 或解析器判定为 `revoke`
  的提示；从 `<newmsgid>`/`<msgid>` 取目标 server_id，先查当前快照再到基线找原文。即使首次
  同步没有旧基线，只要提示仍指向现存原文，也能立即归档。缺失目标编号时不猜邻近消息。
- 信号 2（`source=diff`）：在同一次同步中比较归档里的 `seen_messages` 与当前快照，把从当前
  快照消失的基线消息记为撤回，`recalled_at`/`detected_at` 取发现时刻。只存在 1000 条滚动窗口
  且当前条数或旧基线达到 1000 时，早于当前最旧消息的消失项跳过；某会话当前一条不剩时整体
  跳过并保留旧基线，防止空文件/整库清空被误判为全体撤回。
- 归档 SQLite 的 `recalls`/`processed_tips` 表与 Popcornnnnnnnn/wechat-mcp 的 `RecallArchive`
  兼容，可读取其已有归档；本项目额外建立 `seen_messages` 保存自己的基线。`open_existing`
  只读不迁移；`open_for_sync` 才创建/补表。重复同步用 `server_id UNIQUE` 与 `INSERT OR IGNORE`
  去重，移除已记为 diff 的基线项，但保留仍存在的消息。
- **限制**：这是离线批处理，不是实时反撤回守护进程。首次同步前已删除且没有提示指向的消息无法
  恢复；两次同步之间消息出现又消失，没有留下提示也无法被差集看到；清理旧消息可能被记录为
  diff。`media_path` 和原始附件不会在同步时抓取，公开模型丢弃本机绝对路径和带令牌的远程 URL。

## MCP 工具

五个离线工具全部本地只读、无需 engine：`wx_vault_moments`、`wx_vault_favorites`、
`wx_vault_group_members`、`wx_vault_contacts`、`wx_vault_recalls`。参数、返回结构与错误码见
[MCP 服务器](MCP.md#离线扩展库工具不需要微信或-engine)。参数类型/范围写错走 JSON-RPC
`-32602`（例如 `wx_vault_contacts` 的 `limit=0` 或 `>500`、非法 `kind`）；业务错误用 `isError:true` 的结构化 `code`。
需要当前实时数据而非备份快照时，改用走 engine 零注入快照的 `wx_contacts` / `wx_moments` / `wx_favorites` / `wx_group_members`。

下面是 5 个离线工具各自的 `tools/call` params 示例（每个代码块各为一个完整 JSON 对象）：

```json
{"name":"wx_vault_moments","arguments":{"vault_path":"D:\\WxBackup","query":"咖啡","days":30,"limit":20}}
```

```json
{"name":"wx_vault_favorites","arguments":{"vault_path":"D:\\WxBackup","type":"file","query":"报销"}}
```

```json
{"name":"wx_vault_group_members","arguments":{"vault_path":"D:\\WxBackup","group":"12345678@chatroom","limit":100}}
```

```json
{"name":"wx_vault_contacts","arguments":{"vault_path":"D:\\WxBackup","kind":"friend","query":"张","limit":50,"offset":0}}
```

```json
{"name":"wx_vault_recalls","arguments":{"archive_path":"D:\\WxCatalog\\recalls.sqlite","source":"tip","query":"周四"}}
```

## 隐私与验证

- 备份仓库/快照是明文。查询只读打开（加 `query_only=ON`），不产生 `-wal/-shm`；五个离线 MCP 工具不会创建或修改文件。
  实时 `wx_contacts` / `wx_moments` / `wx_favorites` / `wx_group_members` 走 engine 临时只读快照，快照由 engine 自动清理（退出时也清理）。
- 返回模型去除 token、媒体 key/CDN datakey/thumbkey、原始 XML、带签名参数 URL、本机媒体路径；但正文、昵称、备注、群成员、
  位置、文章标题等属于用户数据，分享工具结果前仍需自行检查。日志与错误不包含密钥。
- 合成测试覆盖：清单/快照解析、朋友圈筛选分页、分享字段与分享标题检索、严格 XML 截断/错配/尾部垃圾跳过与脱敏、
  收藏标签/联系人显示名/`contacts_available` 降级/必需列 schema 校验/严格 XML 与 BOM 或乱前缀防泄密/`datasrcname` 回退、
  群 wxid 与唯一群名/备注解析、同名歧义报错、`contact.id` 关联与 `group_nick`/新显示名优先级/未解析计数、通讯录 8 类
  `kind` 分类（`friend` 排除 `local_type=3` 缓存、`all` 合并 `stranger`）、`query` 多字段与排序分页、CLI `vault contacts`
  子进程过滤与严格参数错误、ISAAC 已知向量与本地文件解密不覆盖、撤回 tip+diff+重复同步+空会话保护、旧版归档兼容、
  MCP 本地路由（含 live 构建下 `wx_vault_contacts` 不走 engine）与参数/领域错误、4 个实时 MCP 工具纯参数构造与 `-32602` 短路测试。
- **真机核对范围**：已在微信 **4.2.1.57** 真机的只读快照上核对过表结构与字段形态——包括 `SnsTimeLine` 的列与明文 XML、
  `fav_db_item` 的列以及秒级 `update_time` 与 `fromusr`、`contact` 的 `local_type`/`flag`/`delete_flag` 取值分布（确认
  `local_type=3` 为群成员缓存非好友）以及独立的 `stranger` 表。**具体个人数据内容一律不写入测试或文档**，测试只用合成数据；
  上述字段与分布结论不保证未来微信版本不变，后续版本若出现未覆盖的列或 XML 变体，应先以脱敏合成样本补测试再宣称支持。
