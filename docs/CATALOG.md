# 统一解析档案库与 GUI 范围控制

> 结论先说：`dbbackup run` 负责把加密数据库解密存成明文快照，`dbbackup media` 负责把本地附件文件原字节内容寻址保全；`wxlink-catalog` 把快照按范围解析进统一档案库，**默认增量合并（不删旧记录）**，显式 `--mode replace` 才重建。GUI 的“数据与备份”“聊天档案”两页负责控制范围、导入外部记录、内存预览图片和导出静态站点；M21 起**纯离线 CLI**（`--no-default-features`）能运行全部 `catalog` 子命令，**纯离线 GUI**（`wxlink-gui --no-default-features` 或完整版 `--offline`）完全不启动或连接 engine。MCP 的 `wx_catalog_*` 四个工具在档案库建好后只读检索（MCP 构建目前仍链接 core/uia，纯离线 MCP 构建属于暂缓的公开发布准备）。
> 2026-12-24 已用真实微信快照里的 4 个低附件会话验证通过（524 条消息、8 个附件），备份和测试产物随后已删除。

## 数据流

```text
运行中的微信 db_storage                 本机附件目录 msg/{attach,file,video}
        │  wxlink dbbackup run                │  wxlink dbbackup media（纯文件，完整/离线 CLI 均可）
        │  （只读内存取密钥→解密）             ▼
        ▼                                   <vault>\media\<sha256> + media-manifest.json
<vault>\manifest.json + objects\<sha256>.db
        │  wxlink catalog ingest（默认 merge 合并） / 显式 --mode replace / GUI 解析
        ▼
<catalog.sqlite> + attachments\<sha256>.<ext>
        │
        ├─ wxlink catalog list / GUI“聊天档案”（可离线预览图片）
        ├─ MCP wx_catalog_*（本地只读，无需微信/engine）
        ├─ wxlink catalog site / GUI“生成站点” → index.html + chat-*.html + media/ + site.json
        └─ 外部导入：wxlink .db/.json/.html、通用 JSON、CSV
```

Catalog 是派生层，删掉后可以从原始快照重建；原始快照不被解析过程修改。

## 解析范围

| 维度 | 行为 |
|---|---|
| 会话 | 不传 `--chats` 或 GUI 未扫描时 = 全部；传了 wxid 列表 = 只解析这些会话 |
| 时间 | `--days N` = 最近 N 天；`--after` / `--before` 支持 Unix 秒和 `YYYY-MM-DD[ HH:MM:SS]`，两端包含 |
| 消息类型 | 不传 `--kinds` = 全部；传了按解析后的 `kind` 精确匹配（text/image/file/voice/video/quote/chat_record/...） |
| 附件 | `none` 不处理；`locate` 只记录媒体状态；`copy` 把定位到的原始附件按 SHA-256 复制到 catalog 同级的 `attachments/` |
| 入库模式（M21） | `--mode merge`（**默认**）增量合并，只新增/更新，不删旧记录、多规则互不覆盖；`--mode replace` 显式重建所选会话。GUI 用“入库方式”单选 |
| 自动执行 | 规则保存在 catalog 的 `rules` 表；GUI 的开关写入 `auto_run`，由 `wxlink catalog auto` 读取执行；**`auto` 永远使用 `merge` 合并，不会执行替换重建** |

重要边界（M21 起）：

- 原始数据库快照由 `dbbackup run` 备份；按会话/时间/类型筛选发生在**解析入库层**，不是截断加密库文件。
- **默认合并不删旧**：同一会话再次按规则解析时只做 `ON CONFLICT` 语义的插入/更新，窗口外历史保留；例如先全量入库再跑 `--days 30` 规则不会删掉 30 天前的档案，文本规则与图片规则也不会互相覆盖。显式 `replace` 只替换本次选中会话的现有记录，且**本次匹配为 0 条时仍保留原记录**（防止窗口写错把会话清空）。
- **消息身份与查询**：`server_id > 0` 时以 `<chat_wxid>:srv:<server_id>` 为稳定键，分片文件改名也不重复插入；旧版 `<chat_wxid>:<shard>:<local_id>:...` 键在下次合并时原地认领更新（不改变 Catalog `schema_version = 1`）。时间条件下推到 SQL `WHERE create_time`，过滤后才读取正文 blob。合并报告里的 `inserted / updated / unchanged` 是真实动作计数；`messages` 是本次匹配处理数；`attachments` 是附件引用次数（兼容旧字段），实际新建附件记录看 `attachments_added`。
- **无引用附件不会自动删**：模式切换、外部 replace 或更新引用后可能留下零消息引用的附件记录/文件，由 `catalog gc-attachments`（默认只读预览，`--apply` 执行）处理，执行时再次在事务里核对零引用且只删本库 `attachments/` 标准位置文件。手工把外部文件关联到已有消息可用库接口 `Catalog::attach_archived_file`。
- `ingest --attachments copy` 复制的是定位到的原始文件字节（包括 `.dat` 密文）；查看时才由内存消费层按需解密，不改归档原件。`MediaIndex` 定位不到或微信从未下载到本地的附件只记 `media_status`——**本地从未下载过的附件，任何纯本地备份方式都拿不到**。
- 附件文件长期保底已由独立的 `dbbackup media` 提供（把 `msg/{attach,file,video}` 原文件按内容寻址存进备份仓库 `media/`，源文件以后被微信清理也不会从备份仓库消失），用法见 [BACKUP.md](BACKUP.md#附件媒体文件保全与仓库清理m21)。它按配置的单文件上限跳过超大文件并明确报告 `oversize` 计数，且只覆盖上述三个目录而非全量所有微信缓存目录。

## 命令行

```powershell
# 1) 从备份仓库列出候选会话
wxlink catalog chats --vault D:\WxBackup

# 2) 只解析勾选的低附件会话；最近 90 天；只要文本和图片；附件复制进档案库
wxlink catalog ingest --db D:\WxCatalog\catalog.sqlite --vault D:\WxBackup `
  --chats "wxid_a,wxid_b" --days 90 --kinds text,image `
  --attachments copy --name "低附件会话" --save-rule

# 3) 查看已解析会话 / 按条件查消息
wxlink catalog conversations --db D:\WxCatalog\catalog.sqlite
wxlink catalog list --db D:\WxCatalog\catalog.sqlite --kinds image --days 30 --limit 100

# 4) 保存规则后重复执行，或运行所有 auto_run 规则
wxlink catalog ingest --db D:\WxCatalog\catalog.sqlite --vault D:\WxBackup --rule "低附件会话"
wxlink catalog auto --db D:\WxCatalog\catalog.sqlite --vault D:\WxBackup

# 5) 外部导入：auto 会识别 wxlink 导出、通用 JSON、CSV
wxlink catalog import --db D:\WxCatalog\catalog.sqlite D:\old\old_phone.json --conversation "旧手机群"
wxlink catalog import --db D:\WxCatalog\catalog.sqlite D:\old\wxlink_export.db --format wxlink

# 6) 生成完全脱离 WxLink 的只读静态站点（输出目录必须尚不存在）
wxlink catalog site --db D:\WxCatalog\catalog.sqlite --out D:\WxExport\2026-12-24 --title "我的聊天档案"

# M21：纯离线 CLI（--no-default-features）同样支持以上全部子命令；
# 不传 --db 时取 WXLINK_CATALOG_DB 或 <数据根>/catalog/catalog.sqlite，--data-dir 可指定数据根：
wxlink catalog --data-dir D:\WxData import D:\old\chat.json
wxlink catalog --data-dir D:\WxData list --search 周报 --json
wxlink catalog --data-dir D:\WxData site --out D:\WxExport\new-site --json

# 默认增量合并；只有明确重建某条规则所选会话时才加 --mode replace（auto 不接受也不执行 replace）
wxlink catalog ingest --db D:\WxCatalog\catalog.sqlite --vault D:\WxBackup --chats wxid_a --days 30 --mode merge

# 无主附件清理：默认只读预览，确认输出清单后再加 --apply
wxlink catalog --data-dir D:\WxData gc-attachments --json
wxlink catalog --data-dir D:\WxData gc-attachments --apply
```

入库统计字段：`mode`（`merge`/`replace`）、`inserted`、`updated`、`unchanged`（三者之和 = `messages` 本次处理条数）、`attachments`（附件引用次数）与 `attachments_added`（新建附件记录数）。通用 JSON/CSV 里没有本地消息 ID 的记录按内容哈希加同内容出现序号生成稳定键（不再用数组下标），文件前面新增不同文本的消息后重导也不会把旧记录重复插一遍；同一秒完全相同的两条消息也能各自保留。

调试或临时目录也可用 `--snapshot <已解密目录>` 代替 `--vault`；`--account-dir` 可显式指定原始账号目录，用来定位附件。

## 离线附件预览与只读静态站点（M20）

### 附件恢复规则

`wxlink_catalog::assets::load_offline_image` 从 Catalog 已复制的附件仓库读取文件，复用 `wxlink-media` 的纯离线解密：普通图片头直接识别，V0 XOR、V1 AES 无需额外密钥，V2 AES 需要调用方显式传入 16 字节账号图片密钥。返回的明文只放在内存；不探测微信进程、不写回 `.dat` 原件。

- GUI 聊天档案卡片的“离线预览图片”适用于图片和 `.dat`。桌面内嵌显示只解码 PNG/JPEG；GIF、BMP 等其他已识别格式可能提示用静态站点或原工具查看，不声称桌面已支持全部图片格式。
- GUI 页首“V2 图片密钥”是密码框，只存在本次界面进程内存；界面状态的调试输出已脱敏，不写配置、日志、Catalog 或站点。CLI 可用 `catalog site --img-key <密钥>`；它会像其他命令行选项一样可能留在终端历史或进程参数中，敏感环境优先用 GUI 输入。
- 图片文件大小上限 64 MiB；GUI 解码分辨率另限单边不超过 8192 且不超过 4000 万像素，超出时明确报错。V2 缺密钥、密钥不匹配、格式损坏分别给出不同提示。
- 已归档的非加密普通附件可在卡片点“打开原文件”，交给 Windows 默认关联程序。`.dat` 密文不直接交给系统程序；本切片不解码语音、视频或加密的非图片文件。

### 静态站点用法与边界

```powershell
wxlink catalog site --db D:\WxCatalog\catalog.sqlite --out D:\WxExport\2026-12-24
# 也可加 --title "标题"、--img-key <V2图片密钥>、--json 输出报告；等价入口是 GUI 聊天档案页“生成站点”。
```

输出目录是一个可直接用 `file://` 打开的快照包，不需要服务器、WxLink、微信、engine 或网络：

| 输出 | 内容 |
|---|---|
| `index.html` | 纯本地目录页，列出会话标题、消息数、最近时间和来源，相对链接到各会话第 1 页；存在多页会话时附「分页直达」区列出每页链接 |
| `chat-<id>.html` / `chat-<id>-pN.html` | 每个会话第 1 页为 `chat-<id>.html`，超过 2000 条的后续页依次为 `chat-<id>-p2.html`、`chat-<id>-p3.html`……复用内嵌 JSON 的自包含阅读器（搜索、发送人/类型筛选、日期跳转、深浅主题、图片灯箱；无外部脚本/样式/字体/图片 URL）；页底附「上一页 / 第 N 页 / 下一页 / 回到目录」纯数字相对链接（无空尾页、末页不出悬空下一页链接） |
| `media/<sha256>.<实际扩展名>` | 直接可显示的明文图片、V0/V1/显式密钥 V2 恢复后的图片（明文 PNG/JPEG 等），以及非图片附件的原样副本（浏览器作为下载链接） |
| `site.json` | 机器可读清单：schema、标题、生成时间、会话/消息总数；`pages` 数组每会话一项，`file` 指第 1 页文件名、`messages` 为该会话消息总数（保持旧清单消费方兼容）；不含密钥和原件绝对路径 |

- **只读且不改入参**：CLI 用只读连接读 Catalog；实测导出前后数据库与附件文件哈希不变。输出先写同父目录的临时目录，全部成功才改名；目标已存在直接拒绝，不覆盖旧站点、不回滚或混入旧文件。要更新就换新目录重新生成，当前不是增量发布工具。
- **不伪装缺件**：缺失附件在页面显示“归档附件文件缺失”；缺 V2 密钥或密钥不匹配显示对应中文徽标且不发布密文；损坏或超限图片显示“图片暂不能离线预览”。CLI `--json` 报告字段 `images_plain`、`images_decrypted`、`files_copied`、`media_files`、`images_need_key`、`attachments_missing`、`images_skipped` 与 `bytes_written`，GUI/CLI 同时给出人读摘要。
- **发布的是明文内容（默认私有 ACL）**：恢复的图片与非图片副本写到输出目录后就是未加密明文文件；导出先在同父目录 staging 目录写入（staging 已收紧为当前用户私有 DACL），rename 为最终目录后保留该私有权限，页内文件自动继承。只读指页面不写回归档，不是加密；如果把整个目录拷给别人或同步到云盘，会脱离本机 ACL 保护，请按聊天内容敏感级别妥善保管。
- **范围与内存上界**：导出全部会话的全部已入库消息（游标分批读取，每批最多 `DEFAULT_PAGE_SIZE` = 2000 条 + 1 条 lookahead 判下一页，不在内存累积单会话全部 `MessageView`，也不再二次克隆记录数组），每 2000 条一个自包含 HTML 分片。CLI 报告中的 `pages` 是写出的会话 HTML 页片总数，`messages` 是导出的总消息条数。尚未提供增量重建、语音/视频转码、加密非图片文件解密或 V2 密钥持久化。
- **隐私/转义**：所有会话名、消息与附件名按文本处理；页面内嵌 JSON 对 `< > &` 做脚本安全转义，目录页做 HTML 转义。只读取 Catalog 自己 `attachments/` 下的归档文件，拒绝被篡改为绝对路径或带 `..` 的 `stored_path`。

## MCP 离线检索

`wxlink-mcp` 新增四个本地工具，直接只读打开已经建好的 Catalog；它们不探测 engine、
不加载 payload、不连接微信，也不会解析快照或导入数据。路径取 `db_path` →
`WXLINK_CATALOG_DB` → WxLink 数据目录下 `catalog/catalog.sqlite`，不会自动建库。

| 工具 | 作用 | 关键参数 |
|---|---|---|
| `wx_catalog_stats` | 先看档案覆盖：来源/会话/消息/附件计数、首末消息时间、类型分布、各来源明细 | `db_path?` |
| `wx_catalog_conversations` | 按最近活跃列会话，拿 `conversation_id` 或 `source_id` | `search?`、`source_id?`、`limit?`、`offset?` |
| `wx_catalog_search` | 跨会话/来源/年份检索消息，正文、引用、发送人、会话名的不区分大小写子串匹配；从新到旧 | `query`、`conversation_id?`、`source_id?`、`kinds?`、`after_time?`、`before_time?`、`days?`、`limit?`、`offset?` |
| `wx_catalog_timeline` | 单个会话的时间线；默认从早到晚，也可从新到旧 | `conversation_id`、`kinds?`、`after_time?`、`before_time?`、`days?`、`order?`、`limit?`、`offset?` |

时间和分页约定：

- `after_time`/`before_time` 两端都包含；支持 Unix 秒整数、`YYYY-MM-DD`、`YYYY-MM-DD HH:MM:SS`。
  `days=N` 是最近 N 天，同时给 `after_time` 时取更近的下界。
- 搜索默认 50 条（最大 500），时间线默认 100 条（最大 500），会话默认 100 条（最大 1000）；
  都有 `total` 或 `returned` 配合 `has_more`，`offset` 取已取走的条数。
- 搜索命中带 `conversation_id` 和 `create_time`。读命中附近上下文时用
  `wx_catalog_timeline(conversation_id, before_time=create_time)` 取之前最近的若干条，
  再用 `after_time=create_time` 取之后的消息。
- 不存在的会话编号返回 `conversation_not_found`；库不存在 `catalog_unavailable`；
  损坏/不是 Catalog `catalog_invalid`。失败不会创建空库或 `-wal/-shm`。

例如 AI 客户端可以直接发：

```json
{"name":"wx_catalog_search","arguments":{"query":"跨年","conversation_id":3,"kinds":["text"],"after_time":"2025-01-01","limit":20}}
```

完整工具描述与返回字段见 [MCP 服务器](MCP.md#离线-catalog-工具不需要微信或-engine)。

## Catalog 表

- `sources`：来源类型（`wechat_snapshot` / `wxlink_archive` / `external_json` / `external_csv`）、标签、账号、路径、指纹、导入时间。
- `conversations`：来源 ID、账号、会话 wxid、显示名、类型（direct/group/official/imported）、最近时间。
- `messages`：来源 ID、会话 ID、稳定标识 `origin_key`、分片、local_id、sort_seq、时间、本地类型、解析后的 `kind`、发送人、正文、引用、详情 JSON、媒体状态、附件 ID。
- `attachments`：SHA-256、大小、MIME、扩展名、原始文件名、原路径、仓库相对路径。
- `rules`：规则名、JSON 规格、`auto_run`。
- `runs`：每次解析/导入的计数与状态。

微信快照解析时：

- 会话名通过 `contact.db` 的 `username` 反推 `Msg_<md5(username)>`，不读 `SessionTable` 家族。
- 发送者通过每个分片的 `Name2Id(rowid, user_name)` 解析；群消息优先使用解析出的 `group_sender`。
- `message_N.db` 跨分片同名 `Msg_` 表会合并；`origin_key` 带会话、分片、local_id、sort_seq、时间。

## 外部导入格式

### wxlink 导出

- `.db` / `.sqlite`：读取带 `decoded_messages` 的 wxlink SQLite 快照；
- `.json`：读取 `ExportBundle`；
- `.html` / `.htm`：读取内嵌 `wxlink-data` JSON。

### 通用 JSON

顶层可以是消息数组，或 `{ "messages": [...] }` / `{ "records": [...] }`。每条消息支持：

```json
{"time":"2026-01-01 10:00:00","sender":"张三","text":"你好","kind":"text","quote":"可选引用"}
```

别名：时间 `create_time/time/timestamp/datetime/date`；发送人 `sender/from/author`；正文 `text/content/message/body`；类型 `kind/type/msg_type`；会话 `conversation/chat/session`。

### CSV

支持带引号、转义引号、引号内逗号和换行，表头使用上面同名字段。示例：

```csv
time,sender,text,kind,conversation
2026-01-01 10:00:00,张三,"你好，世界",text,外部群
```

每个外部文件/目录是一个独立 `source`，查看时带来源徽标，不自动与本机账号合并。

## GUI

顶栏下面新增页面切换：`实时会话` / `数据与备份` / `聊天档案`。

### 数据与备份

- 填写档案库、备份仓库、原账号目录；`打开/刷新档案库`、`扫描聊天列表`。
- 会话列表支持搜索、全选当前、全不选；逐个勾选要解析的会话。
- 时间：留空或最近 7/30/90/365 天、自定义天数。
- 消息类型：多选；不勾表示全部。
- 附件：不处理 / 只定位 / 复制进档案库。
- 规则名 + 自动执行开关；`保存解析规则`、`按当前范围解析入库`；已保存规则可载入/删除。
- 状态区显示后台任务、最近一次解析/导入计数和错误。

### 聊天档案

- 左侧会话列表带来源、消息数、最近时间；可看全部或单个会话。顶部可直接修改“档案库文件”路径并点“打开/新建”（路径不存在时 `Catalog::open` 新建空库，不覆盖已有库）。
- 搜索、最近天数、消息类型筛选后点“查询”生效。
- **常驻一行“导入记录”栏**：文件路径 + 格式（auto/json/csv/wxlink）+“导入”按钮和当前方式提示（默认“默认合并，不删旧”），首屏不用展开大面板就能同时看到导入入口和聊天内容；会话名与合并/重建单选放在下方折叠的“导入选项”里。
- 消息卡片显示来源徽标、时间、发送人、类型、正文、引用、媒体状态、已归档附件信息；图片卡显示“离线预览图片”，`.dat` 不提供直接外发原件，普通非加密附件显示“打开原文件”。
- 页首“离线附件与发布”：V2 图片密钥密码框只活在本进程；预览面板在内存显示 PNG/JPEG 及尺寸/格式/是否解密/大小，可关闭；错误直接在面板内显示。静态站点输入框默认建议全新 `exports/archive-site-<时间戳>` 目录，“生成站点”成功后自动把输入框推进到下一个新建议目录（仍严格拒绝覆盖已存在目录）；旁边“预览无主附件”先列零引用附件和字节数，核对后点“确认清理无主附件”才执行。

### 数据与备份（M21 新增控件）

- “入库方式”单选：默认“合并（只加/更新，不删旧记录）”或“重建所选会话”；文字明确提示 `auto` 永远合并。
- “附件文件保全与旧备份清理（纯文件操作）”卡：单文件上限 MiB（默认 512，0=不限）+“备份附件文件到媒体仓库”；保留库版本数（默认 5）、媒体版本数（默认 3）、最小年龄小时（默认 24）+“预览可清理的旧备份”。预览展示清单后，只有**仓库路径与全部保留参数都和预览时一致**才能点“确认按上述参数清理旧备份”；改动任一项会自动禁用确认按钮并提示重新预览（执行时后台仍会加锁重算）。

### 纯离线 GUI 与运行边界（M21）

- 完整版 GUI 中，档案解析/导入/预览后台任务本身只读写本地文件，不要求 engine 在线；但完整版 GUI 进程默认会连接（必要时拉起）`wxlink-engine` 并在后台请求实时会话状态，所以完整版界面在档案页上写的是“当前页只读写本地档案；实时服务状态见上方指示灯”，不再笼统声称整个进程完全离线。
- 要进程级完全不碰 engine，使用**纯离线 GUI**（`wxlink-gui --no-default-features`）或给完整版 GUI 加 **`--offline`**。该模式下：
  - 不创建 `net` 工作线程、不调用 `ensure_engine`、不连接命名管道、不起常驻托盘线程；`GuiApp.net = None` 且 `request()` 拒绝一切实时请求，关窗口直接退出进程。
  - 默认进入“聊天档案 / 导入”页，顶栏绿色提示“纯离线档案模式（已锁定）”并显示数据根目录，页签只有“聊天档案 / 导入”和“数据与备份”，隐藏实时会话、engine/微信/注入/bot 灯、bot/发送按钮与配置编辑器入口。
  - 离线互斥体按数据根路径哈希区分：同一数据根只开一个窗口，不同 `--data-dir` 可以并排开多个离线窗口；与完整版 GUI 互斥体互不冲突。
  - `--data-dir` 同时决定默认档案库 `<data_root>/catalog/catalog.sqlite`、默认备份仓库 `<data_root>/backups/wechat-db` 和默认站点建议目录 `<data_root>/exports/...`。

## 只读体检

`wxlink doctor --catalog <catalog.sqlite>` 只读检查 schema 版本、`PRAGMA quick_check`、来源/会话/消息/附件计数以及同级 `attachments/` 文件是否存在、大小是否一致；报告只含数量，不含消息正文、会话名或附件原名。详见[只读诊断](DIAGNOSTICS.md)。

## 实机验证（2026-12-24）

用 `dbbackup` 把 `message_0..3` + `contact.db` 临时归档到 `%TEMP%\wxlink-cat-vault`（744.3 MiB，5 个库），然后：

- `catalog chats --vault` 发现 385 个候选会话；
- 选 3 个低活动会话解析：52 条消息、0 个附件、3.90s；
- 另选一个 472 条消息的会话做附件样本：8 个附件、2.26s；`attachments/` 实际生成 8 个文件（.1/.dat/.pdf/.docx）；
- 最终临时 Catalog：4 个会话、524 条消息、8 个附件；筛选 image=22、file=5、该会话 text=360；
- 通用 JSON 导入 + 真实 Catalog 的 GUI 读取路径验证通过；GUI 两页用合成演示数据截图验证（`shots/catalog-backup.png`、`shots/catalog-records.png`）；
- 临时 vault、catalog、附件、解密检查目录和 GUI 实机截图已删除；未保留任何备份物。

验证命令：

```text
cmd /c "build.bat clippy --workspace --all-targets --offline -- -D warnings"
cmd /c "build.bat test --frozen"
```

结果：**823 通过，0 失败，22 忽略**。

## M20 合成验证（2026-12-24）

本切片不访问真实微信数据；以上历史真机验证只覆盖旧有的解析/附件复制，不替新消费能力背书。

- 单元/集成：`wxlink-catalog` 覆盖普通图片与 DOCX 区分、V0 内存恢复、V2 正确密钥恢复、错误密钥/缺密钥分支、64 MiB 上限、缺文件、站点转义/缺密钥徽标/源文件只读/拒绝覆盖；`wxlink-gui` 覆盖 PNG/JPEG 解码为 RGBA、非图片拒绝、密码框状态脱敏。实际数量以根 [PROJECT-STATE](../PROJECT-STATE.md) 顶部全量结果为准。
- 真实 CLI（debug）：合成 Catalog 2 个会话/8 条消息，包含明文 PNG、V0 XOR `.dat`、V2 缺密钥 `.dat`、PDF 原样副本及带字面 `<b>&` 的文本。`catalog site --json` 返回 `media_files=3`（1 明文图、1 解密图、1 PDF）、`images_need_key=1`、其余缺失/跳过为 0；导出只读前后 Catalog 的 5 个文件 SHA-256 全不变；对同一输出目录再次运行 exit 1 且 index 哈希不变。
- 真实 Chrome（headless，`file://`，禁用扩展、临时配置目录）：执行脚本后的 DOM 有 6 个 `.msg-row`，两条图片分别引用 `media/<sha>.png` 可实际加载，PDF 为本地下载链接，V2 显示“V2加密图片(缺密钥)”且没有伪造图片节点，消息中的 `<b>` 以字面文本显示。截图见 [归档页操作](../work/m20-offline-archive/gui-records-actions.png)、[归档页预览面板](../work/m20-offline-archive/gui-records-preview.png)（截图特性夹具，不是真实解密结果）、[站点目录](../work/m20-offline-archive/site-index.png)、[会话页](../work/m20-offline-archive/site-chat.png)。测试临时目录最后删除。

## M21 合并、纯离线与保全验证（2026-12-24，全部合成数据）

- 单元/集成：Catalog 新增覆盖窄规则合并不删旧、多规则共存、显式 `replace` 只重建所选会话且零匹配保留原记录、分片改名与旧 `origin_key` 原地认领零重复、外部局部导出合并与同秒重复消息去重、无主附件预览只读与共享引用/非标准路径保护、`attach_archived_file` 配合真实归档预览磁盘零写入；GUI 新增离线对象无网络句柄且拒绝实时请求、`--data-dir` 默认路径、清理确认参数锁定测试。全量 **933 通过、0 失败、23 忽略**（67 组），纯离线 GUI **156 通过**、纯离线 CLI **12 通过**（含真实子进程跑命令帮助与端到端流程）。
- 纯离线 CLI 行为测试（`--no-default-features`）实跑 `catalog import/list/site`（默认 `--db` 由 `WXLINK_DATA_DIR` 或 `--data-dir` 决定）和 `gc-attachments` 预览/执行；独立外部脚本两次同路径重叠导入验证总数 3 → 5（`inserted=2, unchanged=1`）后，1 个无主附件只在 `--apply` 后删除，已关联 PNG 保留，再经纯离线 CLI 导出静态站点核对 HTML 与媒体文件。
- 纯离线 GUI 与“完整版 + `--offline`”都把会写标记的假 `wxlink-engine.exe` 放在同目录测试：均 exit 0、假 engine 从未启动、`wxlink-engine` 进程数为 0、未创建 `bot-config.toml`、隔离 `TEMP` 零残留。
- 新截图（合成数据实拍，无截图纹理夹具，路径为临时 `subst` 盘不含用户名）：
  - [纯离线档案首屏与紧凑导入栏](../work/m21-offline-fixes/offline-gui-records.png)
  - [真实归档 PNG 内存预览面板](../work/m21-offline-fixes/offline-gui-preview.png)（预览动作由 screenshot 特性专用钩子调用生产 `preview_catalog_image` 触发，读取的是磁盘 Catalog 的归档 PNG；正式二进制不含该钩子）
  - [合并模式与媒体/旧备份预览清理控件](../work/m21-offline-fixes/offline-gui-backup.png)
