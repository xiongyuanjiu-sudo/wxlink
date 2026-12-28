# Windows 开发环境

## 数据目录预览

`wxlink paths` 显示本次参数下**实际会被程序采用**的数据根、配置文件、限流配置、草稿/心情状态、默认档案库和默认备份仓库路径（人读或 `--json`）。支持 `--data-dir <目录>`、`--use-runtime`、`--config <文件>`、`--legacy-paths` 参数；相对路径按当前工作目录解析为绝对路径。预览是纯函数计算，不建目录、不迁移配置、不读配置正文。

数据根优先级：`--data-dir` > 环境变量 `WXLINK_DATA_DIR` > exe 同目录 `portable.flag`（便携 `<exe>/runtime`）> 标准目录 `%LOCALAPPDATA%\WxLink`。`wxlink migrate` 仍显式用 `--data-dir` 指定迁移目标，不与 `paths` 的无参默认混淆。

## 复制旧配置与状态

当前开发机的旧个人配置、草稿心情状态和旧限流配置已按用户要求删除，**不执行个人数据迁移**；下面命令保留给需要自行迁移的用户，不代表本机还留有旧数据。

`wxlink migrate "D:\旧目录" --data-dir "D:\新目录"` 默认只列出计划，末尾加 `--apply` 才执行。目标的父目录须存在，目标自身须不存在。复制前退出可能写入这些文件的程序。配置可能含私人信息，请选择受控目录。

只检查旧目录第一层。`bot-config.toml`、它的数字时间戳备份和 `rate-limit.toml` 进入 `config/`，`bot-state.json`、`bot-drafts.json` 进入 `data/`。不跟随文件链接，不扫描其他配置位置、临时状态或聊天归档。

配置与状态分散时可以列出多个旧目录，例如 `wxlink migrate "D:\旧配置" "E:\旧状态" --data-dir "D:\新目录"`。预览列出每个文件的来源和去向。请确认各目录属于同一账号。每个目录都应包含可迁移文件；如果目标文件重名，即使内容相同也会停止，请先在单独目录整理需要的副本，保留原件。

复制完成后逐字节核对暂存副本，通过后才将同级暂存目录改名为目标目录。普通错误会清理暂存文件；断电或进程被强制终止可能留下 `<新目录>.migrating-<进程号>`，确认无复制任务后可手工清理。原件始终保留，复制不会切换正在使用的数据目录。

启用新目录前，可用相同的来源和目标再次只读复核：

```powershell
wxlink migrate "D:\旧配置" "E:\旧状态" --data-dir "D:\新目录" --verify
```

`--verify` 与 `--apply` 互斥。复核以旧目录当前可迁移的文件为准，要求目标有 `config/` 和 `data/`，允许多出缓存等文件。发现缺失或内容差异时报告首个问题并退出，不改动两边副本。迁移后任一方继续写入都可能产生差异。来源目录、目标目录及参与核对的文件请使用普通目录和文件，避免符号链接和联接点。

## 首次初始化与目录选择（M21 起）

`wxlink init [--data-dir <目录> | --use-runtime] [--json]` 在全新或已有目录里幂等创建 `config/`、`data/`、`cache/` 与 `config/bot-config.toml`（只接受普通目录/普通文件、拒绝符号链接）。若配置文件已存在，一个字节都不改（`config_created=false`）；新建的配置是安全默认：

- `targets = []`、`allow = []`（bot 启动的严格校验必须非空，所以默认配置**绝不会启动自动回复**，白名单为空拒绝一切发送）；
- `draft_mode = true`、`resident = false`（不驻留注入模块）。

应用启动与诊断读写分开（M21 关键修复）：

| 参数 | 选中的配置与状态目录 | 共享数据根（档案库、备份默认路径） | 目录未初始化时行为 |
|---|---|---|---|
| 不指定 / `--use-runtime` | 运行根下 `config/bot-config.toml`，状态在 `data/` | 运行根本身 | 启动类入口（GUI/engine/bot 路径解析、`init`）自动初始化安全配置；doctor/paths 只读不写 |
| `--data-dir <目录>` | `<目录>/config/bot-config.toml`，状态在 `<目录>/data/` | 该目录 | 同上；`--data-dir` 同时让 GUI/Catalog/MCP 默认档案库与默认备份仓库都落到该目录 |
| `--config <文件>` | 指定文件，草稿/心情在**该文件旁** | `--data-dir` 若同时给出则用它，否则用默认/环境数据根 | 显式文件不存在仍报错（防止写错路径静默新建）；`gui_selection` 要求 `--config` 文件存在 |
| `--legacy-paths` | 旧规则：exe/祖先/工作目录查找 `bot-config.toml`，状态在配置旁 | 默认/环境数据根（或 `--data-dir`） | 旧行为，供兼容旧脚本显式选择 |

限流配置：`WXLINK_RATE_LIMIT` 环境变量最优先；运行模式下默认看 `<运行根>/config/rate-limit.toml`（不存在表示未配置、不限流），不再偷偷回退到仓库根的旧 `rate-limit.toml`。草稿/心情状态与 `bot-runtime` 开关、`cache/` 表缓存规则与上表一致；共享 LLM 配额和共享限流计数**有意继续放在 `%TEMP%\wxlink-llm-quota.json` / `wxlink-ratelimit.json` 跨运行根共享**，防止切换目录绕过额度限制（升级/迁移时不要误把它们按目录拆分）。

宿主配置与 bot 启动校验拆开（`BotConfig::load_host/parse_host` 对比 `load/parse`）：

- engine/GUI 读写宿主配置只要求 TOML 语法、字段类型、段落位置与未知字段合法，因此空 `targets=[]` / `allow=[]` 的配置可以正常读取、正常保存和打开界面。
- **启动 bot**（GUI 点启动、`bot_set`、独立 `wxlink-bot`、试算）仍执行严格语义校验：非空 `targets`、非空 `allow` 白名单、至少一条规则等，不满足直接中文报错且不发送。engine 的 `auto_restore` 看到空 `targets` 明确返回不启动。bot 正在运行时若保存了 bot 字段不完整的配置，正在运行的 bot 保持原参数不被坏配置重载，界面收到说明文字。

GUI 启动时：

- 完整版 GUI 按解析出的 `Selection`（默认 Runtime 标准根或便携根）先幂等初始化运行根，再把同一选择传给 engine 启动与握手（`expected_root`）；`--config` 仍要求文件已存在。已有 Engine 根不符时保持断开、不替换对方进程。完整版 GUI 是单实例（互斥体 `wxlink_gui_single_instance`）。
- 纯离线 GUI（`wxlink-gui --no-default-features`）或完整版加 `--offline` 时，完全不建网络线程、不拉起也不连接 engine；单实例互斥体按数据根路径哈希区分（同一数据根单开、不同 `--data-dir` 可并排开），窗口关闭即退出。

## 核对实际路径

```powershell
wxlink init                              # 初始化默认数据根（也可 --data-dir 指定）
wxlink paths --json                      # 打印与实际启动一致的路径 JSON（只读预览）
wxlink paths --data-dir "D:\我的数据"
wxlink doctor --paths-only               # 核对默认运行根（未初始化时报告 paths.selection 失败但不建目录）
wxlink doctor --paths-only --use-runtime --json
wxlink doctor --paths-only --data-dir "D:\我的数据" --json
wxlink doctor --paths-only --config "D:\旧配置\bot-config.toml"
```

`doctor --paths-only` 与 `wxlink paths` 使用同一个纯 `PathPlan`，因此初始化后两者报告的 `config / rate_config / drafts / mood / runtime / tables / catalog` 路径逐项一致（有子进程回归测试守着）。doctor 不查询运行中的服务、不探测微信进程、不读配置正文，也不会替你初始化目录；若你只传 `--vault` 或 `--catalog` 而不传运行目录参数，只查对应离线仓库，不会因默认运行目录尚未初始化而判失败。文件位置被目录占用、父目录被文件占用或路径无法检查时列出出错位置与处理建议，检查失败退出码为 1（`--json` 仍输出 JSON）。路径可能包含 Windows 用户名，分享报告前请检查。

完整只读体检、`--vault` 备份仓库检查（含媒体 `vault.media`）、`--catalog` 解析档案库检查和隐私边界见[只读诊断](../DIAGNOSTICS.md)。

| 文件 | 运行模式（默认） | Legacy 模式（显式 `--legacy-paths`） |
|---|---|---|
| Engine 自动发送开关 | `data/wxlink-bot-runtime.json` | `%TEMP%\wxlink-bot-runtime.json` |
| 表清单缓存 | `cache/wxlink-tables.json`（`cache/` 初始化时建，文件首次写入时生成） | `%TEMP%\wxlink-tables.json` |
| 默认档案库 / 备份仓库 | `<数据根>/catalog/catalog.sqlite` / `<数据根>/backups/wechat-db` | 同一 `<数据根>` 规则 |
| 限流和 LLM 配额计数 | 继续跨运行根共享 `%TEMP%` 下的 `wxlink-ratelimit.json` 和 `wxlink-llm-quota.json` | 同左 |

迁移不复制自动发送开关。新目录缺少开关文件时，Engine 恢复为 dry-run。切换目录不会重置共享计数，但系统清理临时目录仍可能导致计数丢失。其他文件见[运行文件分类与迁移边界](runtime-files.md)。

## 独立离线构建

在仓库根执行。单独指定输出目录，避免覆盖完整版同名程序。`--frozen` 要求本地已缓存依赖。

```powershell
cmd /c "build.bat build --frozen --release -p wxlink-cli --no-default-features --target-dir target/offline"
.\target\offline\release\wxlink.exe --help
cmd /c "build.bat test --frozen -p wxlink-cli --no-default-features"
cmd /c "build.bat test --frozen -p wxlink-message"
cmd /c "build.bat test --frozen -p wxlink-archive --features backup"
cmd /c "build.bat test --frozen -p wxlink-assistant --test offline_contracts"
cmd /c "build.bat test --frozen -p wxlink-bot --no-default-features --test host_sources"
cmd /c "build.bat test --frozen -p wxlink-engine --no-default-features --features events --test event_sources"
./scripts/architecture.ps1 -Offline
```

离线版 CLI 支持：

- `archive`、`vault`；
- **`catalog`**（M21 移入公共离线模块，支持 `init/chats/ingest/import/conversations/list/rules/auto/site/gc-attachments`；`--db` 省略时取 `WXLINK_CATALOG_DB` 或 `<数据根>/catalog/catalog.sqlite`，`--data-dir` 可在参数任意位置指定数据根）；
- **`dbbackup`** 的纯文件子命令 `media / status / restore / restore-media / prune`（不含需要内存取密钥的 `run` 和系统计划任务 `schedule`，调用它们会返回非 0 并提示需完整版）；
- `init`、`paths`、`migrate` 和 `doctor --paths-only`（不带 `--paths-only` 的离线 `doctor` 仍按契约返回 2，防止离线版悄悄去探测微信进程）。顶层实时/发送命令（如 `status`、`send`）返回退出码 2。离线帮助里列出的每个命令及子命令 `--help` 都有子进程测试保证退出码为 0。

纯离线桌面端编译与运行：

```powershell
cmd /c "build.bat build --frozen --release -p wxlink-gui --no-default-features --target-dir target/offline-gui"
.\target\offline-gui\release\wxlink-gui.exe --help
.\target\offline-gui\release\wxlink-gui.exe --data-dir "D:\我的数据"
# 也可以在完整版 GUI 上显式加 --offline，进入同一条不建网络线程、不拉起/连接 engine 的代码路径
```

默认构建仍启用 `host`（CLI 与 GUI 都是 `default = ["host"]`）。`offline_contracts` 从合成 HTML 快照组装上下文并覆盖离线决策与旧配置兼容，不调用模型。依赖方向与兼容入口见[架构决策](../decisions/0001-offline.md)。

## 构建与测试

需要 Windows x64、Git、PowerShell 7、Rustup、Visual Studio C++ Build Tools 和 Windows SDK。构建与默认测试无需登录微信。在仓库根执行：

```powershell
.\dev.ps1 setup          # 检查 MSVC、SDK，安装项目工具链和 cargo-deny
.\dev.ps1 check          # 检查所有成员和测试目标
.\dev.ps1 test           # 运行默认隔离测试
.\dev.ps1 lint           # rustfmt 检查和 Clippy；不写源码
.\dev.ps1 ci             # lint、check、test、cargo-deny
.\dev.ps1 release        # 构建未签名产物
.\dev.ps1 inventory      # 统计工作树中 Git 跟踪的 Rust 文件和依赖
.\dev.ps1 benchmark      # 在临时目录测量 HEAD，忽略未提交改动
```

日常命令都通过 `build.bat` 调用 Cargo。仅检查原生工具路径可运行 `cmd /c "build.bat tools"`。安装工具后先在线运行一次 `ci`，缓存依赖和 RustSec 数据库。缓存齐全时可给 `check`、`test`、`lint`、`ci`、`release` 追加 `-Offline`；盘点和基线测量默认离线。测试临时目录、真实环境测试限制与签名步骤见[发布说明](../RELEASE.md)。

Rustup 根据 `rust-toolchain.toml` 选择版本与组件。`setup` 负责安装；普通构建关闭 Rustup 自动安装，避免离线检查意外联网。`lint` 与 CI 共用格式检查和 Clippy 步骤，遇到失败即停止。检查不会改写源码；需要应用格式时运行 `cmd /c "build.bat fmt --all"`，然后检查差异。

工作区成员统一继承 `[workspace.lints.rust]`，编译器警告会导致失败。新增 crate 也要在自己的 Cargo.toml 中写 `[lints]` 和 `workspace = true`。编辑器约定见 `.editorconfig`；Git 对批处理文件使用 CRLF，Rust 和 PowerShell 源码使用 LF。
