# 数据库解密、归档与定时增量备份

> 结论先说：`wxlink dbbackup run` 把「只读取每库密钥 → 解密并校验 → 明文快照归档 → 定时增量跳过」串成一条命令；M21 新增纯文件 `dbbackup media` 把本地附件原字节一并内容寻址保全，并补上默认只读预览、确认后才执行的 `dbbackup prune`。
> 2026-12-24 在 4.2.1.57 实机上跑通的是数据库快照部分：账号下 33 个库，26 个已打开的库全部归档（23 个标准 SQLite 完整性通过，3 个 FTS 索引库缺微信自定义分词器），7 个未打开的库仍取不到密钥；M21 新增的媒体备份与 prune 只用合成文件验证，未在真实微信媒体目录跑全量。

## 它备份的是什么

`db_storage` 下的整库明文 SQLite 快照，不是会话级 HTML / Markdown 导出，也不是 `.wxarc` 加密容器。

```text
db_storage\**\*.db
  → 只读扫描运行中的微信内存，按 salt 取每个库自己的 raw key（或从本机 keyring 取）
  → 复制源库 + 可选 -wal 到暂存区
  → SQLCipher 4 流式解密（逐页 HMAC-SHA512）
  → PRAGMA integrity_check（FTS 索引库因缺 MMFtsTokenizer 单独标记）
  → SHA-256 内容寻址写入 objects\<sha256>.db
  → manifest.json 记录版本历史、大小、页数、检查结果
```

备份仓库默认不指定；建议放在 `%LOCALAPPDATA%\WxLink\backups\wechat-db`，也可以 `--out` 指到其他盘。

## 命令

```powershell
# 跑一次：自动找微信账号目录下所有 .db
wxlink dbbackup run --out "$env:LOCALAPPDATA\WxLink\backups\wechat-db"

# 只跑指定库（可逗号分隔子串）
wxlink dbbackup run --out D:\WxBackup --only message_0.db,contact.db

# 指定账号目录 / 输出 JSON
wxlink dbbackup run --out D:\WxBackup --account "C:\Users\me\Documents\xwechat_files\wxid_xxx"
wxlink dbbackup run --out D:\WxBackup --json

# 查看仓库
wxlink dbbackup status --out D:\WxBackup
wxlink dbbackup status --out D:\WxBackup --json

# 还原最新版本或历史版本（输出文件必须不存在）
wxlink dbbackup restore --out D:\WxBackup message_0.db D:\restore\message_0.db
wxlink dbbackup restore --out D:\WxBackup message_0.db D:\restore\old.db --version 69e522a0

# M21：附件媒体文件备份（纯文件复制，不读微信内存、不取密钥；完整版与纯离线 CLI 均支持）
wxlink dbbackup media --out D:\WxBackup --account-dir "C:\Users\me\Documents\xwechat_files\wxid_xxx"
wxlink dbbackup media --out D:\WxBackup --account-dir "D:\acct" --only-dir attach,file --max-mib 1024 --json

# M21：还原已备份的媒体文件到新路径（校验 SHA-256，输出文件必须不存在）
wxlink dbbackup restore-media --out D:\WxBackup report.pdf D:\restore\report.pdf
wxlink dbbackup restore-media --out D:\WxBackup <SHA256前缀> D:\restore\old-version.dat

# M21：清理旧版本与无引用对象——默认只读预览清单，确认后加 --apply 才执行（完整版与纯离线 CLI 均支持）
wxlink dbbackup prune --out D:\WxBackup --keep-db-versions 5 --keep-media-versions 3 --min-age-hours 24
wxlink dbbackup prune --out D:\WxBackup --keep-db-versions 5 --apply --json

# Windows 计划任务（默认每小时；只备份数据库 run，不含 media）
wxlink dbbackup schedule --out D:\WxBackup --install
wxlink dbbackup schedule --out D:\WxBackup --install --daily 03:30
wxlink dbbackup schedule --out D:\WxBackup --install --minutes 30
wxlink dbbackup schedule --out D:\WxBackup --show
wxlink dbbackup schedule --out D:\WxBackup --remove
```

`restore` 会先核对对象文件 SHA-256 与清单一致，再复制到目标路径；不会覆盖已有文件。
还原出的 `.db` 是普通明文 SQLite，可继续交给 `export-chat --from-db` 或任意 SQLite 工具处理。

## 增量规则与仓库结构

```text
<out>\
  manifest.json              数据库版本历史、每库最近状态、源文件指纹（media 命令不会改它）
  objects\<sha256>.db        数据库明文快照对象；相同内容只存一份
  media-manifest.json        附件媒体文件清单、源路径指纹与版本历史（独立文件，仅 media 备份产生）
  media\<sha256>             附件原始字节内容寻址对象（不加分扩展名、不解密 .dat）
  .staging\                  运行中的源副本/解密/媒体复制中间文件（.part 超 24h 残留持锁清理）
  .run.lock                  单实例运行锁（run、media、prune --apply 共用同一把锁）；崩溃超 6 小时视为过期
  run-backup.cmd             计划任务启动脚本（仅 schedule --install 生成）
  logs\scheduled.log         计划任务输出
```

纯离线 CLI（`wxlink-cli --no-default-features`）支持 `dbbackup` 的 `media`、`status`、`restore`、`restore-media`、`prune` 五个纯文件子命令（共用完整版同一份实现）；`run`（需读微信内存取密钥解密）和 `schedule` 只在完整版提供，离线版调用它们会明确报错说明需完整版。

- **源文件没变**：清单里的 `source_fingerprint` 记录主库与 `-wal` 的大小、mtime；一致时直接标 `unchanged`，不解密、不复制。
- **源文件有写入**：重新解密并算明文 SHA-256；哈希与上次一致仍记 `unchanged`，不新增对象；哈希变化才新增 `objects\<sha256>.db` 并追加历史版本。
- **重试**：解密或完整性检查失败最多重试 3 次。复制/解密期间源文件又变化时，快照仍可保存，但清空指纹，下一次强制重新校验。
- **FTS 索引库**：`contact_fts`、`favorite_fts`、`message_fts` 的每页 HMAC 都能通过，标准 SQLite 因缺 `MMFtsTokenizer` 无法执行 `integrity_check`；清单标为 `fts_tokenizer_missing`，对象照常保存，不算失败。

## 密钥缓存

- 每个库的 raw key 按文件头 16 字节 salt 存在 `%TEMP%\wxlink-sqlcipher-keys.json`（`wxlink decrypt` / `wxlink key` / `dbbackup run` 共用）。
- 旧的单密钥 `%TEMP%\wxlink-sqlcipher-key.json` 继续保留并作为回退。
- 自动模式先查两份缓存，并用当前库第 1 页的 HMAC-SHA512 验证；旧钥匙或别的库的钥匙不会被采用。只有缓存未命中才读微信内存，取到后立刻校验。
- `dbbackup run` 每次只为需要重新解密的库建一次共享内存索引：多把 salt 在第一遍扫描中一起找，指向 salt 的指针对齐查找，最后逐库还原并校验。发现的一批新钥匙合并写一次缓存；未变的库不进入扫描。
- 缓存只用于离线复用：某个库被微信打开过一次、密钥被记录后，即使之后关闭也能解开；没有主密钥派生，**没打开过的库仍然解不开**。
- 密钥不写进备份仓库，也不出现在清单或计划任务脚本里。

## 边界

- **明文风险与私有 ACL / 一键加密**：`objects\*.db` 是解密后的完整聊天数据库明文 SQLite（`media\` 则保留 `.dat` 原始字节未解密，两者都含敏感内容）。自 2026-12-25 起，`dbbackup` 在创建/写入时会把仓库根目录及 `objects/`、`media/`、`.staging/`、`logs/` 收紧为当前用户与 `SYSTEM` 独占的受保护私有 DACL（新对象自动继承；已有旧文件若早于该版本落盘，仍建议自查目录权限），仍建议配合 BitLocker。需要离线分享或长期冷备时，直接用内置的一键加密命令把整个仓库目录打成加密 `.wxarc`（纯文件操作，纯离线 CLI 也支持，**不删除原明文仓库**，确认能解包后再自行清理明文原件）：

```powershell
# 推荐用环境变量传口令，避免口令留在终端历史；也可用 --password <口令>
$env:WXLINK_ARCHIVE_PASSWORD = '换成强口令'
wxlink dbbackup pack --repo D:\Backups\wxlink-db --out D:\Backups\wxlink-db-20261225.wxarc --json
Remove-Item Env:WXLINK_ARCHIVE_PASSWORD

# 解包回新目录核对（同样不覆盖已有文件）
$env:WXLINK_ARCHIVE_PASSWORD = '换成强口令'
wxlink archive unpack --archive D:\Backups\wxlink-db-20261225.wxarc --out D:\Backups\wxlink-db-restore --password $env:WXLINK_ARCHIVE_PASSWORD
```

  输出的 `.wxarc` 文件也设为私有权限。注意：打包产物是某一时刻的加密快照副本，**不再具备增量备份能力**；要保留增量能力就继续使用原明文仓库目录（靠私有 ACL/BitLocker 保护）。也可继续用通用的 `wxlink archive pack` 打包任意目录。
- **不是 VSS 事务快照**：当前是复制 `db` + `-wal` 后解密并做完整性检查，失败重试；微信正在高频写入时可能拿到稍旧或需要下次重试的快照，不等同于卷影复制。
- **7 个库仍缺密钥**：`biz\biz.db`、`contact\fmessage_new.db`、`contact\wa_contact_new.db`、`ilinkvoip\ilinkvoip.db`、`message\message_revoke.db`、`newtips\newtips.db`、`wcfinder\wcfinder.db`。它们当前未被微信打开；等对应功能打开过、密钥进入 keyring 后再跑即可补上。
- **历史不会自动删除**：对象按内容去重，库内容或媒体文件每次变化都会追加历史版本。需要腾空间时由用户显式运行 `dbbackup prune`（默认只预览，确认清单后 `--apply` 才删除无引用对象）。
- **调度范围**：`schedule` 生成的计划任务只执行 `dbbackup run`（数据库快照），不自动执行 `media` 或 `prune`。计划任务以当前用户、仅登录时运行，需要微信已运行并登录；`wxlink.exe` 移动位置或仓库换路径后需要重新 `--install`。
- **不是会话归档**：不改变 `wxlink archive` 的 `.db/.json/.html` 检索与 `.wxarc` 加密格式；数据库级快照、媒体文件对象仓库和会话级导出是不同层。

## 附件媒体文件保全与仓库清理（M21）

### `dbbackup media`：把附件原文件存进长期仓库

- **为什么单独加它**：数据库备份只含 `.db`；以前 `catalog ingest --attachments copy` 只在解析入库那一刻去账号目录找文件，之后微信清理缓存或文件过期，备份里就没有这份附件了。`media` 直接把磁盘上已有的附件文件原字节存进 `<out>\media\<sha256>`，**源文件之后被删除也不会从备份仓库删掉**。
- **范围**：`<账号目录>\msg\` 下的 `attach`、`file`、`video` 三个目录（`--only-dir attach,file` 可指定子集；目录名做白名单字符校验防路径穿越）。符号链接、目录联接点等重解析点一律跳过并计 `skipped_special`。
- **不取密钥、不解密**：`.dat` 加密图片按密文原字节保存（V2 缺密钥也能先保住原件！），普通图片/文件/视频同样原样保存；需要看内容时后续再用离线预览或导出工具处理。
- **增量与去重**：记录每个源相对路径的 `size + mtime_ns` 指纹；未变化且对应 `media/<sha>` 对象存在、大小一致时直接跳过。内容相同的新路径不重复存对象（物理新增字节按实际落盘对象计算）。内容变了才追加 `history` 版本并更新 `latest`。
- **复制一致性**：边复制边流式计算 SHA-256，写完后复核源文件大小和 mtime；复制期间源文件还在变就重试（最多 3 次），仍不稳定记 `error` 等下次重跑，不把变动中途的不稳定字节混进去。仍完整的部分对象会落盘，重跑时未变项自动跳过。
- **超限不静默**：`--max-mib` 默认 512 MiB（`0` 表示不限），超限文件计 `oversize` 并在文本/JSON 报告与 `status`/`doctor` 中显式提醒；若之前已备份过该路径的旧版本，超限不会改变它已有的 `latest` 归档版本。
- **还原**：`restore-media` 支持传相对路径 key（如 `file/report.pdf`）、唯一文件名后缀或 **SHA-256 前缀**（≥8 位十六进制前缀命中哪个历史版本就默认还原哪个版本，也可显式加 `--version <前缀>`）。还原前核对对象大小并重算 SHA-256 与清单比对；输出到不存在的目标路径，拒绝覆盖已有文件。

### `dbbackup prune`：先列清单，确认后再清

- **默认预览（不加 `--apply`）**：纯只读运行（不拿运行锁、不写清单、不删任何文件），输出：
  - `history_entries_to_remove`：会从现在清单的 `history` 数组移除的版本条目数（元数据条数，不等于要删同样多个文件）；
  - `object_files_to_delete` 与 `candidate_bytes`：真正不再被任何保留版本引用、且过最小年龄保护的对象文件数与预计释放字节；
  - 前 30 个待删对象的相对路径与原因（`--json` 给出完整 `items` 数组）。
- **执行（`--apply`）**：先获取共享 `.run.lock`（此时 `run`、`media` 或其它 `prune --apply` 都进不来）→ **在锁内重新读取当前清单并重新计算计划** → 先原子写入更新后的 `manifest.json`（保留未识别扩展字段）和 `media-manifest.json` → 清单里不再有任何引用指向它们之后才删除对象文件。先更新清单再删文件，保证任何崩溃点都不会留下“清单引用了已删对象”的状态。
- **多重保护规则**：
  1. `--keep-db-versions` 与 `--keep-media-versions` 必须 `>= 1`（默认分别 5、3；写 0 直接拒绝执行），且 `latest` 始终保留并保持在 `history` 中。格式异常、读不出合法 SHA 的历史条目永不丢弃（拿不准就保留）。
  2. 只要对象仍被**任意一个库或任意一个媒体路径**保留的 `latest`/`history` 引用（包括多个库共用同一哈希对象的情况），文件绝不删除。
  3. 最小年龄保护 `--min-age-hours` 默认 **24 小时**：刚写入磁盘、可能还没写进清单的新对象不会被清掉（改为 0 只对测试或明确立即清理使用，仍要求无引用）。
  4. 只处理 `objects\<64位十六进制>.db` 和 `media\<64位十六进制>` 严格命名的普通非链接文件；其它名字的文件（例如用户在目录里放的说明文件）和符号链接永远不碰（计入 `skipped_unmanaged_files`）。

## 只读体检

`wxlink doctor --vault <备份目录>` 只读检查备份清单、版本状态计数和引用对象是否存在、大小是否一致，不输出 `last_error`、源路径、媒体文件名或消息正文，也不重算对象 SHA-256。M21 起新增 `vault.media` 检查项：同时有数据库和媒体清单、或只有媒体备份（尚无 `manifest.json`）都能检查，媒体对象缺失/大小不符/最近复制报错报 `FAIL`，有 `oversize` 跳过报 `WARN`。`dbbackup status` 也在人读末尾追加媒体汇总、在 `--json` 顶层增加 `media` 对象。需要重算哈希时用 `restore` 或 `restore-media` 还原到不存在的新文件。详见[只读诊断](DIAGNOSTICS.md)。

## 2026-12-24 实机验证

- 第一次全量：33 个库 → 新增 23 个标准库，7 个无密钥，3 个 FTS 当时误报失败（随后修复归类）；新归档约 1.02 GiB，28.85 秒。
- 修复后重跑：新增 contact 新版本 + 3 个 FTS 索引库（174.9 MiB），22 个未变；第三次：26 个未变、7 个无密钥、0 失败，2.20 秒。
- 当时仓库：33 个库入库记录，26 个有版本，28 个历史版本（contact 与 session 各多一个版本），对象约 1.19 GiB。
- 还原 `message/message_0.db`：279.6 MiB，SHA-256 与清单一致，`PRAGMA integrity_check = ok`，188 张表 / 179 张 `Msg_*` 表。
- 28 个归档对象逐一重算 SHA-256 与对象名一致，清单里的 28 个引用全部存在（0 缺失、0 哈希不符）。
- 计划任务 `WxLink-DBBackup-66c28dfd` 实测手动触发两次：第一次 `LastTaskResult = 0`，日志「33 个库，未变 26，无密钥 7，失败 0，1.32s」；第二次实际捕获到 session.db 新版本（352.0 KiB，2.05s），证明定时路径的增量归档真实生效。
- 用户随后明确只做功能验证、不需要保留个人备份；计划任务已移除，上述备份仓库与对象已删除。后续解析/备份验证只用临时目录，测试完即清理。
- 全程只读扫描微信内存；运行前后 5 个 `Weixin` 进程全部 `Responding = True`。
