# 个人归档（离线）

> 面向「已经导出的聊天记录」：翻旧消息、按条件检索、打成一个加密文件带走。
> 全程只读写本地归档文件，**不注入、不依赖微信在线、不需要 engine 常驻**。

## 为什么归档不经过 engine

`wxlink export-chat` 导出的文件本身就是完整的会话快照。翻旧记录、做离线检索再要求
微信登录或 engine 在跑会增加不必要的依赖。`wxlink-archive` 独立负责会话列表、跨来源检索和
SQLite 快照只读访问。CLI 通过 `wxlink-core` 保留原入口；旧库补写和加密备份仍在 core。

## 归档来源

`wxlink archive` 识别以下由 `export-chat` 产生的文件：

| 扩展名 | 来源 | 说明 |
|---|---|---|
| `.db` / `.sqlite` / `.sqlite3` | SQLite 快照 | 必须含 `decoded_messages`；只读打开，绝不补写或修改原库 |
| `.json` | JSON 导出 | 含 `meta` 与 `messages` 的 `ExportBundle` |
| `.html` / `.htm` | 可交互 HTML 导出 | 读取内嵌的 `wxlink-data` 数据块 |

- 输入可以是单个文件，也可以是一个目录（递归扫描）。
- 扫描目录时跳过符号链接/联接点、`.git`、`target`、`node_modules` 和 `*_media` 资源目录，
  避免误扫媒体文件或跟随链接跑出归档目录。
- 缺少 `decoded_messages` 的旧库（只能由 `export-chat` 迁出）、损坏或格式不符的文件会被跳过，
  其余来源照常处理，跳过原因写入 `warnings`。
- 默认分别统计每份导出。多份导出有重叠时，可用 `--dedup` 合并重复的检索结果，不修改原文件。
- 标准 JSON 和 HTML 导出按条扫描。外部工具若将 `messages` 排到 `meta` 前面，读取时仍需暂存整组消息。HTML 只读取内嵌数据包，不执行脚本。

## 同时读取多个位置

`list`、`check`、`search`、`timeline` 都支持重复添加 `--source`。可以直接选取不同目录中的文件，无需复制、合并或建立索引。

```powershell
wxlink archive list "D:\归档" --source "E:\旧备份"
wxlink archive check "D:\归档" --source "E:\旧备份\项目组.html"
wxlink archive search "D:\归档" "周报" --source "E:\旧备份" --dedup
wxlink archive timeline "D:\归档" --source "E:\旧备份" --source "F:\历史.db" --limit 30 --dedup
```

- 先扫描主位置，再按 `--source` 顺序扫描。重叠目录中规范化路径相同的文件只扫描一次。不同路径的副本仍分别统计；启用 `--dedup` 时优先保留较早指定位置的有效命中。`--limit` 对所有位置合计生效。
- 若某个位置打不开，其他位置有候选文件时仍会继续，原因列在 `warnings` 中。若有位置读取失败且没有任何候选文件，命令报错。附件相对路径始终从各自快照所在目录解析。
- 单位置沿用相对文件名。多位置使用绝对文件名区分同名快照，`--target` 也会匹配路径；`root` 用中文分号分隔各输入位置。路径可能包含用户名，分享结果前请检查。

## 离线重导出（Rust 接口）

`wxlink_archive::export::reexport` 只读加载一份 JSON、HTML 或已有 `decoded_messages` 的 SQLite 快照。可按时间（含两端）、发送者和消息类型过滤，输出为 HTML、Markdown、JSON、CSV 或 SQLite。调用示例：

```rust
use std::path::Path;
use wxlink_archive::export::{reexport, ExportFormat, ExportOptions};

let options = ExportOptions {
    format: ExportFormat::Json,
    out_path: "selected.json".into(),
    kinds: vec!["text".into()],
    ..Default::default()
};
let report = reexport(Path::new("snapshot.db"), &options, None, |_| {})?;
```

更换来源只需更换输入路径。其他读取器可以通过 `export_from_source` 提供元数据和消息列表。该入口也允许宿主在过滤之后处理附件。`reexport` 保留已有附件描述，不复制文件；输出到不同目录时相对路径可能失效。独立库不会补写旧库。完整命令 `export-chat --from-db` 保留旧库补写能力。离线 CLI 的命令集未变。

重导出会将来源载入内存，增量合并还会读取已有目标。请为输出指定不同文件。验证来源互换、取消和失败处理：`cmd /c "build.bat test --frozen -p wxlink-archive --test reexport"`。

## 增量导出

已有 `export-chat --incremental`（简写 `--inc`）继续使用原输出路径。增量更新会修改目标文件，`archive search --dedup` 只影响检索结果。

- JSON 和 HTML 以已有记录为准。同一批次有重复记录时，只计一次新增。合并后重新统计消息总数、最大时间戳和最大排序序号，保留前后两批分片名。双方都有账号或会话标识且对应标识不一致时停止合并。旧快照缺少标识时，无法据此确认身份。
- 离线重导出为 SQLite 时，增量模式按上述规则合并已解码记录，在同一事务内重建快照表。新建或覆盖时先写同目录暂存库，完成后才替换目标。中断可能留下 `.wxlink-export-<进程号>-<序号>.tmp`。此处只描述离线快照，不改变实时导出原始表的流程。
- JSON 和 HTML 的合并仍需把记录载入内存。输出时直接序列化到同目录临时文件，完成写入和同步后才替换目标。更新前请预留一份完整输出所需空间，不要同时更新同一文件。此保证仅覆盖快照文件，不含附件目录。
- Markdown 增量更新沿用同样的临时文件替换流程。文件尾部保留最近 60 秒内各批次的去重标识，旧版无逐条时间的标识按旧水印时间处理。超过窗口的历史记录可能重复。若水印损坏或后面追加了手写内容，请先备份并检查文件末尾。
- CSV 增量导出逐行检查旧文件，按分片和本地 ID 去重，仅保存本批候选标识。缺少任一标识时只能在批内去重。支持带或不带 UTF-8 BOM 的 WxLink 表头、多行正文和末行无换行的文件。表头不符、列数异常、时间戳无效或引号未闭合时停止更新，请先备份并检查原件。
- CSV 有新增时会将历史字节复制到同目录临时文件，逐条写入新增记录并同步后替换原件。请预留一份完整输出所需空间，并避免并发更新。进程中断可能留下含私人数据的 `.wxlink-<进程号>-<序号>.tmp`，确认没有任务使用后可清理；重试时仍以正式文件为准。没有新增时不会重写文件。

## 检查附件与统计消息

```powershell
wxlink archive check .\archive
wxlink archive check .\archive --json
```

按来源分别统计消息类型、日期和附件状态。JSON 的 `days` 使用快照显示日期。每条本地附件引用计一次，重复快照分别计算。仅远程、未下载和仅定位到原文件的附件只统计状态，不访问原文件或网络。

`local` 为应有本地副本的引用数，`present` 为找到的普通文件数，`size_checked` 为比对了字节数的引用数。SQLite 没有附件大小列，JSON / HTML 中大小为 0 也按未知处理。检查路径和大小无法发现等长的内容损坏。

`problems` 统计缺失、不可读、路径异常、大小不符等问题，每份来源最多展示 20 个示例。检查只读取快照所在目录内相对路径的文件元数据，跳过链接和目录联接点。损坏的快照整份跳过，原因在 `warnings`。命令完成时即使发现异常也返回成功，自动化检查请同时查看 `problems` 和 `warnings`。

## 列出会话与检索

SQLite 列表和普通检索直接使用当前行的文本，跳过详情 JSON 解析和媒体对象构造。标准 JSON、HTML 按条扫描。若某行读取失败，该文件此前的命中和计数也会丢弃。检索和时间线仍遍历所有行，`--limit` 只限制返回数量。

```powershell
# 归档目录里有哪些会话（来源、消息数、最近消息时间）
wxlink archive list .\archive --json

# 不需要关键词：跨会话选最近 100 条，按发生顺序阅读
wxlink archive timeline .\archive --limit 100 --dedup

# 只看当天未下载的文件
wxlink archive timeline .\archive --day 2026-01-15 --kind file --media-status not_downloaded --json

# 跨所有来源检索消息正文和引用内容
wxlink archive search .\archive "吃饭" --target 项目群 --sender 李四 `
    --kind text --after 2026-01-01 --before "2026-01-31 23:59:59" --limit 100 --json

# 同时检索已保存的语音转写、合并转发和收藏条目等
wxlink archive search .\archive "周报" --details

# 跨会话查未下载的报告，同一消息的不同导出只返回一份
wxlink archive search .\archive "报告" --media-status not_downloaded --dedup
```

检索语义：

- **`--dedup`**：在筛选后、截断前，按导出账号、会话、分片、消息本地 ID、排序序号和时间戳去重，按输入位置顺序、位置内路径顺序保留首个有效来源。缺账号、会话、分片或本地 ID 时不合并。`matched_sources` 只计贡献了保留命中的来源。额外内存随唯一命中数增长。
- **`--media-status`**：按快照保存的附件状态过滤。`copied` 兼容旧值 `ok_copied`，`none` 包含无附件状态的消息。不检查磁盘上的附件是否存在。

- **`--details`**：扩展到已有转写、描述、文件名、嵌套条目标题与正文、公众号标题与摘要。仅详情命中时，`matched_detail` 返回首个匹配字段的完整文本。每条外层消息只计一次，时间、发送者和类型过滤均按外层消息。默认关闭；开启后需要额外解析详情，不扫描附件内容。

- **关键词**：去掉关键词两端空白，关键词、正文 `text` 与引用 `quote_text` 分别按 Rust `to_lowercase` 转成小写后做子串匹配。关键词不能为空。
- **`--target`**：匹配会话名、会话 wxid 或来源文件路径；`--sender` 匹配发送者 wxid/显示名（自己可写 `我`）。
- **`--kind`**：消息类型精确匹配（`text` / `image` / `file` 等，小写）。
- **`--after` / `--before`**：按消息 `create_time` 过滤，**两端都包含**。时间支持 Unix 秒、
  `YYYY-MM-DD`、`YYYY-MM-DD HH:MM:SS`（本地时间，也接受 `T` 分隔）。
- **`--day YYYY-MM-DD`**：按本机当前时区偏移选择整天（00:00:00 至 23:59:59），不能与 `--after`、`--before` 混用。与现有时间过滤一致，不校正历史夏令时变化。
- **排序与条数**：`search` 需要关键词，按时间从新到旧；`timeline` 无需关键词，先合并筛选并选出最近的消息，再按从早到晚展示，不使用 `--details`。`--limit` 默认 50、上限 500。报告里 `total_matches` 是截断前
  命中总数，`truncated` 表示是否只返回了前 `limit` 条。
- `--json` 输出结构化报告（含 `sources` / `hits` / `warnings` / `seconds`）。

## 加密归档 `.wxarc`

```powershell
# PowerShell 7.1+，输入时隐藏口令，避免把明文写入命令历史
$env:WXLINK_ARCHIVE_PASSWORD = Read-Host '归档口令' -MaskInput
try {
    wxlink archive pack .\archive --out .\backup.wxarc
    if ($LASTEXITCODE -eq 0) {
        wxlink archive unpack .\backup.wxarc --out .\restored
    }
} finally {
    Remove-Item Env:WXLINK_ARCHIVE_PASSWORD -ErrorAction SilentlyContinue
}
```

- `pack` 会包含目录下的全部普通文件（含媒体），也接受单文件。空子目录、权限和时间戳不保留。请先停止更新源文件。
- 同名旧归档会被替换，程序按文件头识别旧归档。需要保留历史版本时，请使用不同的输出文件名。打包不会删除原有明文。
- **口令**：`--password <口令>` 或环境变量 `WXLINK_ARCHIVE_PASSWORD`（推荐）；口令不能为空。
  文件里不保存任何口令校验值，口令错误会表现为分块认证失败。
- **完整性**：整个文件分块加密并逐块认证（encrypt-then-MAC），文件头参数也纳入认证；
  末尾有认证过的结束块。改一个字节、截断、尾部追加垃圾或换错口令都会被拒绝。
- **落盘原子性**：`pack` 先写同目录临时文件，成功后才替换目标；`unpack` 先解到同目录临时目录，
  全部校验通过才改名为目标目录。`unpack` 拒绝已存在的输出目录（不覆盖、不混入旧文件）。
- **路径安全**：归档清单只接受相对路径；`..`、绝对路径、盘符/反斜杠、Windows 保留设备名、
  结尾点/空格、非法字符以及大小写冲突的重复项在打包/解包时被拒绝；打包时遇到符号链接直接报错。
- **适用范围**：这是个人离线备份的防偷看与防损坏容器，不是磁盘加密替代品。归档总长度和分块数量
  仍可见；口令被遗忘无法恢复；弱口令仍可能被离线暴力尝试（PBKDF2-HMAC-SHA256 迭代只是提高成本）。
  请使用足够长的随机口令，并保留独立备份。

## 当前范围与后续

归档命令包含离线 `list` / `check` / `search` / `timeline` / `pack` / `unpack`，无协议改动、无 GUI/MCP 改动。
数据库级的解密、明文归档与定时增量备份由 `wxlink dbbackup` 提供，见 [数据库备份](BACKUP.md)。M20 已提供**基于 Catalog 的只读静态站点**：`wxlink catalog site` 或 GUI“生成站点”输出不联网的 `index.html`、会话 HTML 与 `media/` 副本，规则和边界见 [解析档案库的离线消费与发布](CATALOG.md#离线附件预览与只读静态站点m20)。它不改变本页 `wxlink archive` 的检索/加密包格式，也不是把 `.wxarc` 解密后静态发布；会话级迁移工具仍留待后续。

## 验证

### JSON 和 HTML 合成数据基准

Windows x64，dev 配置，10 万条短文本。每项独立进程运行三次，表中为中位数。整包读取调用原有格式读取函数后取消息数，逐条扫描调用 `list_archive_sessions`。HTML 仅包裹内嵌数据标签。耗时不含生成，峰值工作集包含生成，用 Windows `GetProcessMemoryInfo` 读取。结果仅反映本机列表统计，不含详情搜索或去重。

| 格式 | 整包耗时 | 逐条耗时 | 整包峰值 | 逐条峰值 |
|---|---:|---:|---:|---:|
| JSON | 115 ms | 237 ms | 88.65 MiB | 4.81 MiB |
| HTML | 1193 ms | 1298 ms | 88.62 MiB | 4.82 MiB |

复测：`cmd /c "build.bat run --frozen -p wxlink-archive --example bundle_bench -- stream json 100000"`。将 `stream` 换为 `full` 可对照整包读取，将 `json` 换为 `html` 可对照内嵌数据包。程序输出耗时，工作集需单独测量。逐条读取减少峰值内存，本次两种格式的耗时均有所增加。

### SQLite 合成数据基准

Windows x64，i9-14900HX，Rust 1.99.1，工作区 dev 配置。每次创建一份无索引 SQLite 文件，每百条命中一条，默认返回 50 条。建库后连续三轮，先列表后检索，取各自中位数。生成耗时不计入，未清理系统文件缓存。峰值工作集为 Windows `GetProcessMemoryInfo` 在每轮结束时读取的进程累计峰值，包含样本生成。

| 实现 | 行数 | 列表 | 搜索 | 峰值工作集 |
|---|---:|---:|---:|---:|
| `fd4f121` 整表加载 | 100,000 | 144 ms | 157.4 ms | 71.4 MiB |
| 逐行读取 | 100,000 | 78 ms | 88.6 ms | 7.6 MiB |
| 逐行读取 | 1,000,000 | 790 ms | 873.7 ms | 7.6 MiB |
| `fe4bebd` 本轮对照 | 1,000,000 | 789 ms | 887.5 ms | 未测 |
| 直接使用行内文本 | 1,000,000 | 517 ms | 611.0 ms | 未测 |

复测耗时：`cmd /c "build.bat run --frozen -p wxlink-archive --example archive_bench -- 100000"`。最后的参数为行数。样本只含短文本，结果不能代表真实附件、复杂转发或冷启动性能。

### 中文子串索引实验

**暂不默认建索引。** 原生 SQLite FTS5 `trigram` 每次取连续三个字符，直接查“周报”会漏掉全部命中。实验在相邻字符之间插入 U+001F，让双字词也能构成三个字符；单字词和含 NUL 的查询仍扫描。两种索引都先按 Rust 规则转小写，用带引号的字面短语取候选，再核对原文和引用。正文与引用同时命中只计一条。

复测：`cmd /c "build.bat run --frozen -p wxlink-archive --example fts_bench -- 1000000"`。只接受行数，自动创建和清理合成库。以下为 Windows x64、dev 配置、同一连接连续三次查询的中位数。扫描列取插入分隔符那轮的对照。每次比较完整命中行号序列。实验只读取正文与引用两列，未计入完整记录解码、条件过滤或结果排名，不能与上面的 CLI 检索耗时直接比较。

| 关键词 | 命中行 | 扫描 ms | 原生索引 ms | 加分隔符索引 ms |
|---|---:|---:|---:|---:|
| 报 | 20,000 | 239.0 | 需扫描 | 需扫描 |
| 周报 | 20,000 | 236.2 | 需扫描 | 27.7 |
| 项目周报 | 20,000 | 252.9 | 29.7 | 33.2 |
| wXLINK | 10,000 | 238.7 | 23.3 | 25.7 |
| 普通消息 | 970,000 | 251.3 | 334.0 | 463.3 |
| 没有此词 | 0 | 259.0 | 0.065 | 0.068 |

百万行短文本库为 32.9 MiB。原生索引额外占 46.4 MiB，构建 1.97 秒；插入分隔符后额外占 78.1 MiB，构建 3.34 秒。两种方案都使用 `content=''`，空间按提交后数据库文件增量计算。低命中率时减少了读取量，高命中率时回表复核更慢。后续需验证长文本、增量更新和索引失效处理。正式检索仍只读原快照，未创建索引文件。

### 回归测试

核心单元测试覆盖：三种来源的列表/检索与过滤、只读打开旧库告警、PBKDF2 标准向量、
目录/单文件/空目录加密往返、错口令、密文篡改、截断、尾部垃圾、不安全清单路径与已有目录拒绝。
运行 `cmd /c "build.bat test -p wxlink-formats -p wxlink-archive --locked"` 独立验证文件格式、检索与快照只读行为。
另运行 `cmd /c "build.bat test -p wxlink-core --locked archive_crypto"` 验证备份。用例使用临时目录中的合成数据并自动清理。
