# 只读诊断

`wxlink doctor` 用来回答三个问题：**哪一步坏了、坏在哪个文件或进程、下一步做什么**。它不注入、不改配置、不写微信数据目录，报告默认只包含检查结果、路径和数量，不读取或输出消息正文、会话标题、附件原名或密钥。

## 用法

```powershell
wxlink doctor                                      # 完整只读体检
wxlink doctor --json                               # 机器可读报告（stdout 只有 JSON）
wxlink doctor --help

wxlink doctor --vault "D:\WxBackup"                # 加查 dbbackup 仓库
wxlink doctor --catalog "D:\WxArchive\catalog.sqlite"  # 加查解析档案库

wxlink doctor --paths-only --use-runtime           # 不探测进程，只核对目录
wxlink doctor --paths-only --json --vault "D:\WxBackup" --catalog "D:\WxArchive\catalog.sqlite"
```

`--paths-only` 保持“只查路径元数据”语义，不探测微信、Engine、配置正文或进程，也**绝不替你初始化运行目录**；如果同时指定 `--vault` / `--catalog`，会追加对应的离线检查。M21 起 `doctor` 与 `wxlink paths` 共用纯 `PathPlan` 解析：

- 默认（或 `--use-runtime` / `--data-dir`）按标准/便携/显式数据根解析配置与状态路径；`--legacy-paths` 显式走旧目录查找。
- 若选的是 Runtime 运行根且尚未初始化（缺 `config/bot-config.toml` 或 `data/`），报告 `paths.selection` 失败并在 hint 里给出 `wxlink init --data-dir …` 命令，**不会擅自创建目录**。
- 若只传 `--vault` / `--catalog` 且没传任何运行目录参数，只关心离线数据仓库，此时不因默认运行根未初始化判失败（`paths.config` 缺失也按可选路径处理）。
- 初始化后，`paths --json` 与 `doctor` 的 `paths.config / paths.rate_config / paths.drafts / paths.mood / paths.runtime / paths.tables / paths.catalog` 报同一组路径。

不启用 `host` 功能的离线 CLI（`wxlink-cli --no-default-features`）也支持上述 `--paths-only`、`--vault`、`--catalog`、`--json` 组合；完整实时体检只在默认构建里提供。

退出码：没有 `FAIL` 返回 0（可以有 `WARN`）；出现 `FAIL`、未知参数或缺少参数值时返回 1。诊断参数错误也按 `doctor.args` 失败项输出。

## 检查内容

### 默认（完整只读体检）

| 检查 | 位置 | 能发现什么 |
|---|---|---|
| 微信进程与响应 | 进程快照 | 微信是否在运行、是否有进程不响应 |
| `Weixin.dll` 与 profile | 微信安装目录、`profiles/` | DLL 能否定位、版本是否命中、偏移是否齐全、发送偏移是否标记已验证 |
| 构建产物 | payload DLL、注入器路径 | 文件缺失、为空 |
| 常驻注入 | 进程模块与心跳 | 模块泄漏、心跳不新鲜、开关与模块不一致 |
| bot 配置 | 启动参数选中的 TOML | 文件缺失、结构或语义校验失败；只显示路径、数量和模型名，不显示规则正文 |
| 发送限流 | 实际选中的 `rate-limit` 路径 | 解析失败会静默不限流；报告给出路径和当前限制 |
| LLM 配额 | 配额快照 | 已用尽、接近上限、配额被关闭 |
| WAL 预筛 | 句柄缓存中的路径 | 缓存过期、缺少 `-wal`、正在写入 |
| Engine | 命名管道 `Status` | 未运行、管道卡住、当前发送偏移被护栏暂停、Engine 看到的常驻状态不一致 |
| 崩溃报告 | `%TEMP%\wxlink-crash-*.txt` | 最近 24 小时是否有新的崩溃报告 |
| 密钥缓存 | `%TEMP%\wxlink-sqlcipher-keys.json` | 只读统计有效条目，或指出缓存损坏；不输出任何密钥 |

### 备份仓库（`--vault`）

- 目录不存在、清单缺失、清单损坏/版本不支持。
- 数据库数、历史版本数、正常版本、FTS 缺分词器版本、未知检查结果版本、无密钥库数、最近一次报错库数。
- 清单引用的对象文件是否缺失、大小是否与版本记录一致、哈希字段格式是否有效。
- 只做**存在与大小**检查，不重算对象 SHA-256；需要校验对象内容时运行 `wxlink dbbackup restore` 或 `restore-media`，还原流程会核对实际 SHA-256。
- 不把清单里的 `last_error`、源库绝对路径或消息内容放进报告；需要看失败原因时单独运行 `wxlink dbbackup status --out <仓库>`。
- **媒体备份检查（`vault.media`，M21）**：只要存在 `media-manifest.json`（即使还没有数据库 `manifest.json`，只跑过 `dbbackup media`）也会检查。核对 `media-manifest.json` 引用的 `media/<sha256>` 对象是否存在且大小一致，并统计当前状态为 `oversize`（超限跳过）和 `error`（复制失败）的路径数。缺失/大小不符/无效哈希引用或复制错误报 `FAIL`，仅 `oversize` 跳过报 `WARN`。详情只含数量和字节数，**不包含源文件路径或附件文件名**。

### 解析档案库（`--catalog`）

- 只读打开 SQLite，`PRAGMA quick_check`，`meta.schema_version` 是否为支持的版本。
- 统计 `sources`、有消息的会话数、消息数、已登记附件数及字节数；不查询 `messages.text`、显示名或附件原名。
- 核对 `stored_path` 指向的同级 `attachments/` 文件是否存在、大小是否与登记一致。
- 没有未合并 `-wal` 时用 SQLite `immutable=1` 只读 URI，避免只读检查顺手创建 `-shm`/`-wal`；检测到 `-wal` 时走普通只读连接，以读取已提交帧。
- 只做 `quick_check`，不是完整 `integrity_check`；不做附件 SHA-256 重算。

## 只读与隐私边界

- 不调用 `wxlink-engine` 的写操作，不注入 payload，不读微信进程内存，不执行发送、审批或配置保存。
- 不查询消息数据库正文；`--vault` 与 `--catalog` 也只输出计数、路径和对象元数据。
- 普通报告会显示本机绝对路径，路径里可能含 Windows 用户名；对外分享前请自行检查。
- 不测试 LLM 网络连通性、不确认目录写入权限、不做定时循环采样；这些不是一次只读诊断能证明的。

## 验证

`wxlink-cli` 自带合成测试：

- catalog：只读诊断结果不含合成消息正文/昵称，且不创建或删除伴生文件；
- dbbackup：清单状态与缺失/大小不符对象计数正确，结果不含 `last_error` 文本；
- CLI：`doctor --paths-only --vault ... --catalog ... --json` 在合成仓库和档案库上通过，删除对象后退出码变为 1 并定位到 `vault.objects`；独立 `--paths-only` 仍只返回 `paths.*` 检查。
- 同一组合在离线 CLI（`--no-default-features`）下也通过。
- M21 新增：`tests/cli_commands.rs` 的路径一致性用例用子进程验证 `init` 后 `paths --json` 与 `doctor` 逐项一致且预览/体检零写入；媒体备份用例在完整版与纯离线版都验证只有媒体仓库时 `doctor --vault` 输出 `vault.media` 通过且不泄露 `report.pdf` 文件名或合成账号目录路径。
