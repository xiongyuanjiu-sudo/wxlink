param([switch]$Offline)
$ErrorActionPreference = 'Stop'
$OutputEncoding = [System.Text.Encoding]::UTF8
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

# 检查实际清单（含开发、构建、可选和条件依赖），避免依赖别名或默认功能掩盖反向引用。
$allowed = @{
    'wxlink-common' = @()
    'wxlink-paths' = @('wxlink-common')
    'wxlink-formats' = @('wxlink-message')
    'wxlink-state' = @('wxlink-common','wxlink-paths')
    'wxlink-probe' = @('wxlink-common','wxlink-sqlite-guard')
    'wxlink-ai' = @('wxlink-common')
    'wxlink-message' = @()
    'wxlink-media' = @('wxlink-common','wxlink-message')
    'wxlink-sqlite-guard' = @()
    'wxlink-uia' = @()
    'wxlink-vault' = @('wxlink-common','wxlink-message')
    'wxlink-archive' = @('wxlink-formats','wxlink-paths','wxlink-message','wxlink-common')
    'wxlink-assistant' = @('wxlink-common','wxlink-ai','wxlink-message','wxlink-state','wxlink-paths')
    'wxlink-ipc' = @('wxlink-common','wxlink-paths')
    # 离线解析/界面链不得反向依赖 core：catalog 只复用独立 media/message/archive。
    'wxlink-catalog' = @('wxlink-archive','wxlink-common','wxlink-formats','wxlink-media','wxlink-message')
    'wxlink-gui' = @('wxlink-catalog','wxlink-vault','wxlink-common','wxlink-ipc','wxlink-paths','wxlink-message')
    'wxlink-core' = @('wxlink-common','wxlink-probe','wxlink-ai','wxlink-message','wxlink-media','wxlink-state','wxlink-paths','wxlink-formats','wxlink-archive','wxlink-sqlite-guard')
    'wxlink-bot' = @('wxlink-core','wxlink-assistant','wxlink-ai','wxlink-ipc','wxlink-message')
    'wxlink-cli' = @('wxlink-core','wxlink-common','wxlink-archive','wxlink-ipc','wxlink-assistant','wxlink-formats','wxlink-paths','wxlink-catalog','wxlink-uia','wxlink-vault')
    'wxlink-mcp' = @('wxlink-core','wxlink-ipc','wxlink-message','wxlink-paths','wxlink-catalog','wxlink-uia','wxlink-vault')
    'wxlink-engine' = @('wxlink-core','wxlink-ipc','wxlink-bot','wxlink-assistant','wxlink-ai','wxlink-message','wxlink-vault','wxlink-paths')
    'wxlink-inject' = @('wxlink-ipc')
    'wxlink-payload' = @('wxlink-probe','wxlink-sqlite-guard')
}
$lock = if ($Offline) { '--frozen' } else { '--locked' }
$build = Join-Path $PSScriptRoot '../build.bat'
$raw = & $build metadata --format-version 1 --no-deps $lock --manifest-path (Join-Path $PSScriptRoot '../Cargo.toml')
if ($LASTEXITCODE) { throw '无法读取 Cargo 工作区依赖' }
$packages = ($raw | ConvertFrom-Json).packages
foreach ($pkg in $packages) {
    $name = $pkg.name
    if (!$allowed.ContainsKey($name)) { throw "未登记模块：$name" }
    $deps = @($pkg.dependencies | Where-Object { $_.path -or $_.name -like 'wxlink-*' } | Where-Object {
        # 仅合成快照契约测试可以直接使用格式库。
        !($name -in @('wxlink-assistant','wxlink-bot','wxlink-engine') -and $_.kind -eq 'dev' -and $_.name -eq 'wxlink-formats')
    } | ForEach-Object name | Sort-Object -Unique)
    foreach ($dep in $deps) {
        if ($dep -notin $allowed[$name]) { throw "禁止依赖：$name -> $dep" }
    }
    Write-Host ("{0} -> {1}" -f $name, ($deps -join ', '))
}
foreach ($name in $allowed.Keys) {
    if ($name -notin $packages.name) { throw "缺少工作区模块：$name" }
}
# 独立解析离线构建，防止工作区功能合并掩盖宿主依赖。
function Test-OfflineTree($package, $label, $libraries, $features = @()) {
    $tree = & $build tree --color never --prefix none --format '{p}' --edges normal,build -p $package --no-default-features @features $lock --manifest-path (Join-Path $PSScriptRoot '../Cargo.toml')
    if ($LASTEXITCODE) { throw "无法读取 $label 的实际依赖" }
    $offlineDeps = @($tree | Where-Object { $_ -match '^wxlink-' } | ForEach-Object { ($_ -split ' ')[0] } | Sort-Object -Unique)
    if ($package -notin $offlineDeps) { throw "无法识别 $label 依赖树" }
    foreach ($dep in $offlineDeps) {
        if ($dep -ne $package -and $dep -notin $libraries) { throw "$label 引入了宿主依赖：$dep" }
    }
    Write-Host "${label}：$($offlineDeps -join ', ')"
}
Test-OfflineTree 'wxlink-cli' '离线 CLI' @('wxlink-common','wxlink-paths','wxlink-archive','wxlink-formats','wxlink-message','wxlink-media','wxlink-catalog','wxlink-vault')
Test-OfflineTree 'wxlink-bot' '离线 Bot' @('wxlink-common','wxlink-paths','wxlink-assistant','wxlink-ai','wxlink-message','wxlink-state')
Test-OfflineTree 'wxlink-engine' '离线 Engine 监控库' @('wxlink-message')
Test-OfflineTree 'wxlink-engine' '离线 Engine 事件流程' @('wxlink-message','wxlink-bot','wxlink-assistant','wxlink-ai','wxlink-common','wxlink-state','wxlink-paths') @('--features','events')
# 桌面端的离线档案/设置页不得被 core、payload 或注入器污染依赖树。
Test-OfflineTree 'wxlink-gui' '离线桌面端' @('wxlink-archive','wxlink-catalog','wxlink-common','wxlink-formats','wxlink-ipc','wxlink-media','wxlink-message','wxlink-paths','wxlink-vault')
Test-OfflineTree 'wxlink-payload' '注入体精简内部依赖树' @('wxlink-payload','wxlink-probe','wxlink-common','wxlink-sqlite-guard')
Test-OfflineTree 'wxlink-mcp' '纯离线 MCP' @('wxlink-mcp','wxlink-archive','wxlink-catalog','wxlink-common','wxlink-formats','wxlink-ipc','wxlink-media','wxlink-message','wxlink-paths','wxlink-vault')
$payloadTree = & $build tree --color never --prefix none --format '{p}' --edges normal,build -p wxlink-payload $lock --manifest-path (Join-Path $PSScriptRoot '../Cargo.toml')
if ($LASTEXITCODE) { throw "无法读取注入体依赖树" }
$forbiddenPayloadCrates = @('rusqlite','libsqlite3-sys','image','zstd','zstd-sys','wxlink-ai','wxlink-archive','wxlink-message','wxlink-state','wxlink-media','wxlink-core')
foreach ($line in @($payloadTree)) {
    $crateName = ("$line" -split ' ')[0]
    if ($crateName -in $forbiddenPayloadCrates) { throw "注入体引入了宿主/重型依赖：$crateName" }
}
Write-Host "依赖边界通过：$($packages.Count) 个模块"
