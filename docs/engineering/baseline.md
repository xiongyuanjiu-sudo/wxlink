# 工程基线 · 2026-12-23

起点 `94f9e71`，Windows x64，Cargo 1.99.1。运行 `pwsh -File scripts/inventory.ps1` 可复查当前工作树。统计 Git 跟踪的 `crates/**/*.rs` 物理行，含测试、空行、注释及共享构建助手。行数只用于定位审阅范围。

| crate（省略 wxlink-） | 文件 | 行 | 直接外部包名数 | 直接内部依赖 | 产物 |
|---|---:|---:|---:|---|---|
| core | 40 | 26732 | 15 | — | lib |
| gui | 22 | 13179 | 5 | ipc | wxlink-gui |
| bot | 14 | 8929 | 6 | core、ipc | lib、wxlink-bot |
| engine | 10 | 6291 | 4 | bot、core、ipc | wxlink-engine、wxlink-ctl |
| cli | 15 | 4874 | 4 | bot、core、ipc | wxlink |
| ipc | 8 | 2764 | 3 | — | lib、panic_demo 示例 |
| mcp | 8 | 2724 | 4 | core、ipc | wxlink-mcp |
| payload | 4 | 1881 | 3 | core | cdylib |
| inject | 2 | 345 | 1 | ipc | inject |

合计 124 个 Rust 文件、67,885 行（含 crate 外的 `winres_helper.rs`），19 个文件超过千行。超过两千行：engine/engine.rs 2977、core/export.rs 2619、bot/context.rs 2206、core/adapt.rs 2163。Cargo metadata 声明 18 个不同外部直接依赖；Cargo.lock 有 277 个外部包版本、257 个包名，含其他平台和可选项，不能当作单个可执行文件的链接依赖数。

## 后续拆分的依据

- GUI 只依赖 ipc，保持这一边界。先核对 ipc 的协议类型与 GUI DTO 的重复定义，再决定是否需要独立协议库。
- core 被五个成员直接引用。归档仍复用 export 和 export_fmt；先划清快照读写与在线导出的边界，再验证独立构建的依赖变化。避免抽出一个仍需整个 core 的空壳。
- engine.rs 同时负责运行状态、配置、审批与导出任务。先分离需要真实环境的测试，让重组前后能比较行为。

## 验证口径

预热后 `build.bat check --workspace --all-targets --frozen` 报告 0.23 s；`build.bat test -p wxlink-core --frozen --lib archive::tests` 三项通过，用例 0.31 s。上轮的 717 项通过含存在环境副作用的测试，不能作为离线覆盖率。

## 隔离测试后的基线 · `1370982`

`pwsh -File scripts/benchmark.ps1` 按当前 HEAD 导出临时源码副本，使用空目标目录和已有 Cargo 依赖缓存。命令耗时包括 `build.bat` 设置 MSVC 环境，排除源码解压和清理。增量检查只在临时副本的 CLI main.rs 追加一行注释。测试另用已预热的开发目录。以下是同一台 Windows x64 主机的单次观测，Rust 1.99.1、MSVC 14.44、Windows SDK 10.0.26100.0。

| 项目 | 秒 |
|---|---:|
| 空 target，全工作区 check --all-targets | 26.19 |
| 无改动再次 check | 1.27 |
| CLI 注释变更后 check | 1.42 |
| 空 release 目录，全工作区 build --release | 71.15 |
| 默认测试（719 通过，21 忽略） | 7.33 |

| 未签名产物 | 字节 |
|---|---:|
| wxlink-gui.exe | 5,161,472 |
| wxlink.exe | 3,973,632 |
| wxlink-engine.exe | 3,568,128 |
| wxlink-bot.exe | 1,812,480 |
| wxlink-mcp.exe | 946,176 |
| wxlink_payload.dll | 624,640 |
| wxlink-ctl.exe | 372,736 |
| inject.exe | 291,328 |
