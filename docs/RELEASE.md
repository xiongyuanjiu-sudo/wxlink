# 发布与签名 runbook

> 适用对象：要打正式发布包的人。日常开发只需要 `build.bat test`，不用走完这份清单。
> CI 配置见 `.github/workflows/ci.yml`，本地与远端 CI 统一入口是根目录的 `ci.ps1`。

## 1. 发布前门禁（全部非注入）

```powershell
# 本地一次跑完：格式 + 5 组 Clippy + 独立/离线单测 + 默认测试 + 依赖门禁
powershell -ExecutionPolicy Bypass -File ci.ps1 -Offline
```

核心等价命令（完整列表以 `ci.ps1` 为准；Clippy 共 5 组：workspace 全量、离线 CLI、纯离线 GUI、纯离线 MCP、截图 GUI `wxlink-gui --features screenshot`）：

```powershell
cmd /c "build.bat fmt --all -- --check"                      # 仅检查格式
cmd /c "build.bat clippy --workspace --all-targets --frozen"  # 工作区成员零警告（另有 4 组定向 Clippy）
cmd /c "build.bat clippy -p wxlink-gui --features screenshot --all-targets --frozen"  # 截图 GUI Clippy
cmd /c "build.bat check -p wxlink-message --no-default-features --all-targets --frozen" # 独立消息模型检查
cmd /c "build.bat test --workspace --frozen"                  # 全 workspace 默认测试
cmd /c "build.bat deny --offline check"                       # 依赖门禁（离线）
```

- `build.bat test` 为每次调用创建独立的 `TEMP`、`TMP` 和限流配置路径。正常结束或 Cargo 返回失败后删除临时目录；强制中断可能留下 `wxlink-tests-*`。不要用直接调用 Cargo 的方式替代这个入口。
- 默认测试跳过 `engine_live.rs` 里 14 项会启动真实 engine 的用例（全部默认忽略）。离线覆盖包括消息类型宽度、草稿错误、监控命令、MCP 服务不可用响应、纯离线 CLI/GUI 子进程与组件测试（`ci.ps1` 显式跑 `--no-default-features` 的 CLI 与 GUI Clippy/测试）。真实进程联调需要单独授权，禁止整批执行忽略用例。
- `-Offline` 要求已缓存依赖和 RustSec 数据库；`--frozen` 同时锁定依赖并禁止 Cargo 联网。GitHub Actions 直接运行 `ci.ps1`，在线模式使用 `--locked`，允许下载缺失依赖和更新公告库。
- `rust-toolchain.toml` 固定 **Rust 1.99.1**。本地与 Actions 统一用 `pwsh -File dev.ps1 setup` 准备工具。发布前清除手动设置的 `RUSTUP_TOOLCHAIN` 覆盖。升级工具链请单独提交并重新验证可复现构建。

### 依赖门禁（`deny.toml`）

`cargo-deny` 检查 `advisories`（含 yanked crate）、`bans`、`licenses`、`sources`：

- 只分析 `x86_64-pc-windows-msvc` 目标树（项目只发布 Windows x64）。
- 发现漏洞默认拒收；任何 `ignore` 必须写原因并定期复审。
- `epaint_default_fonts` 把 egui 默认字体以 `OFL-1.1` / `Ubuntu-font-1.0` 带入，属于可分发的字体许可证，已显式加入 allow 列表，不要随手删。
- 2026-12-22 首次接入时修复的依赖问题：`rusqlite` 0.32 → 0.44（bundled SQLite → 3.54+，修复 RUSTSEC-2026-0459）、`serde_derive` 1.0.229（yanked）→ 1.0.230；升级后已重跑全部测试。

## 2. 可复现构建

```powershell
cmd /c "build.bat build --release --workspace --locked"
```

固定输入：

1. **工具链**：Rust 1.99.1（MSVC），`Cargo.lock` 已提交且用 `--locked`，不允许临时解析新版本。
2. **静态 CRT**：`.cargo/config.toml` 固定 `-C target-feature=+crt-static`。
3. **发布 profile**：`opt-level = "s"`、`lto = true`、`codegen-units = 1`、`strip = true`、`panic = "abort"`（同时压缩注入体积）。
4. **确定性 PE**：`crates/winres_helper.rs` 在 release 构建给所有 8 个产物加 `/Brepro`（时间戳改为内容哈希）和 `/DEBUG:NONE`（去掉每次随机的 CodeView RSDS GUID 与绝对 PDB 路径）。调试构建不加，保留 PDB 方便排查。
5. **路径归一化**：`build.bat` 通过 `CARGO_ENCODED_RUSTFLAGS`（用 0x1F 分隔，因为工作区路径可能含空格）追加 `--remap-path-prefix`，把工作区根、`CARGO_TARGET_DIR`、`CARGO_HOME` 以及 `registry\src` 下每个镜像目录映射成固定前缀 `.` / `target` / `cargo`；同时显式写入 `-C target-feature=+crt-static`（覆盖 `.cargo/config.toml` 里的同一项）。这样 panic 位置、`OUT_DIR` 生成代码、依赖源码路径不会随机器用户名、目录、镜像名或构建目录变化。

验证可复现（两个干净 target 目录，产物 SHA256 应逐字节一致；2026-12-22 实测 8/8 一致）：

```powershell
$env:CARGO_TARGET_DIR = "target\repro-a"; cmd /c "build.bat build --release --workspace --locked"
$env:CARGO_TARGET_DIR = "target\repro-b"; cmd /c "build.bat build --release --workspace --locked"
.\target\repro-a\release\wxlink.exe checksums --dir target\repro-a\release --out "$env:TEMP\repro-a.txt"
.\target\repro-b\release\wxlink.exe checksums --dir target\repro-b\release --verify "$env:TEMP\repro-a.txt"
```

（`target\repro-*` 只是验证用临时目录，不提交；验证完可 `Remove-Item -Recurse target\repro-a,target\repro-b`。）

## 3. 校验清单（`wxlink checksums`）

```powershell
.\target\release\wxlink.exe checksums --out target\release\SHA256SUMS.txt
.\target\release\wxlink.exe checksums --verify target\release\SHA256SUMS.txt
```

- 只接受固定 8 个发布产物：`inject.exe`、`wxlink-bot.exe`、`wxlink-ctl.exe`、`wxlink-engine.exe`、`wxlink-gui.exe`、`wxlink-mcp.exe`、`wxlink.exe`、`wxlink_payload.dll`。
- 清单格式 `<小写 sha256>  <文件名>`，按文件名排序，与 GNU `sha256sum` 兼容；stdout 只输出清单，状态信息走 stderr。
- 少一个产物、多一个未知文件、哈希不匹配都会失败（退出码 1）。
- **顺序**：先签名，再生成清单。签名会改写 PE 字节，签名后哈希必然变化。

## 4. 真实 Authenticode 签名 runbook

仓库里的 `wxlink defender --sign-dev` 只用本地自签证书做开发测试；**对外分发必须用受信任 CA 签发的代码签名证书**（OV/EV，证书链含 Code Signing EKU；私钥放在硬件令牌/HSM 或 Azure Trusted Signing，不要导出成明文 PFX 放进仓库）。

1. **签名前**：确认 8 个产物都由同一次 release 构建产出，且 `wxlink defender` 显示 `ver=0.1.0`（或本次发布版本）和正确 `desc`。
2. **签名全部 8 个产物**（尤其是 `wxlink_payload.dll` 和 `inject.exe`，跨进程注入链上任何一个未签名都可能触发安全软件拦截）：

   ```powershell
   $files = @(
     "target\release\inject.exe",
     "target\release\wxlink.exe",
     "target\release\wxlink-engine.exe",
     "target\release\wxlink-ctl.exe",
     "target\release\wxlink-mcp.exe",
     "target\release\wxlink-bot.exe",
     "target\release\wxlink-gui.exe",
     "target\release\wxlink_payload.dll"
   )
   signtool sign /fd SHA256 /tr http://timestamp.digicert.com /td SHA256 `
     /sha1 <证书指纹> @files
   ```

   - `/fd SHA256` 和 `/td SHA256` 必须同时给；`/tr` 用受信任的 RFC 3161 时间戳服务（否则证书过期后签名失效）。
   - 用 `/sha1 <指纹>` 从证书存储选证书可避免把密码写进命令行/历史记录；用 PFX 时用 `/f <pfx>` 交互输入密码，不要把密码放进脚本。
   - Azure Trusted Signing 等云签名按其 `signtool` 插件/dlib 流程替换 `/sha1` 调用即可，文件清单和顺序不变。
3. **验签**：

   ```powershell
   signtool verify /pa /all /v @files
   .\target\release\wxlink.exe defender
   ```

   `wxlink defender` 里 8 个产物的 `sig=` 应为 `Valid`（自签开发证书在未导入受信任根时会是 `UntrustedRoot`，那是预期）。
4. **签名后生成清单**：

   ```powershell
   .\target\release\wxlink.exe checksums --out target\release\SHA256SUMS.txt
   .\target\release\wxlink.exe checksums --verify target\release\SHA256SUMS.txt
   ```

5. **发布内容**：8 个已签名产物 + `SHA256SUMS.txt`；`profiles/*.toml` 随仓库和 `wxlink install` 分发（不单独塞进 release 目录）。在发布说明里贴出 `SHA256SUMS.txt`。

### 本地开发签名（非发布）

```powershell
.\target\release\wxlink.exe defender --sign-dev
.\target\release\wxlink.exe defender --sign-dev --install-dev-cert   # 把自签证书写入当前用户 Root/TrustedPublisher
```

- 只用于本机测试签名链路与 `WinVerifyTrust` 验证；自签证书对外分发仍然是"不可信发布者"，不要把它当正式签名。
- 签名后同样要重新生成校验清单。

### Defender 误报处理

`wxlink defender` 会打印：

- 窄范围 `Add-MpPreference -ExclusionPath` 命令（只限 `target\release` 与 `%LOCALAPPDATA%\wxlink\cache`，禁止排除整个 `%TEMP%`；需要管理员权限，项目不会自动执行）。
- 微软官方误报提交入口（`https://www.microsoft.com/en-us/wdsi/submission`），以 `Software developer` 身份提交**已签名产物**的 SHA256 与用途说明（本地只读/辅助上下文）。

## 5. 发布检查清单

- [ ] `git status` 干净，版本号已更新（`Cargo.toml` 的 `[workspace.package].version`，会写入 `VERSIONINFO`）
- [ ] `ci.ps1`（或 CI）全绿：check 零警告、全部测试通过、`cargo-deny` 通过
- [ ] release 构建两次 SHA256 一致（可复现）
- [ ] 8 个产物都完成真实 Authenticode 签名（含 payload 与 inject）
- [ ] `signtool verify /pa /all` 与 `wxlink defender` 显示 `Valid`
- [ ] 签名后生成并校验 `SHA256SUMS.txt`
- [ ] 纯只读体检：`wxlink doctor`（不注入）无 FAIL
- [ ] `release` 说明包含校验清单与已知未验证项（如未实机验证的 profile 发送）
