# 本地 CI —— 与 .github/workflows/ci.yml 跑同一组非注入检查。
#
# 用法:
#   powershell -ExecutionPolicy Bypass -File ci.ps1            # 在线拉取 RustSec 数据库
#   powershell -ExecutionPolicy Bypass -File ci.ps1 -Offline   # GitHub 不可达时用本地缓存

param([switch]$Offline, [switch]$LintOnly)

$ErrorActionPreference = 'Stop'
$OutputEncoding = [System.Text.Encoding]::UTF8
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$build = Join-Path $PSScriptRoot 'build.bat'
$ciWatch = [System.Diagnostics.Stopwatch]::StartNew()
$timings = [System.Collections.Generic.List[object]]::new()

function Invoke-BuildStep {
    param([string]$Name, [string[]]$CargoArgs)
    Write-Host "==> $Name"
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    & $build @CargoArgs
    $code = $LASTEXITCODE
    $sw.Stop()
    $sec = [math]::Round($sw.Elapsed.TotalSeconds, 2)
    $timings.Add([pscustomobject]@{ Step = $Name; Seconds = $sec })
    if ($code -ne 0) {
        Write-Host "失败: $Name (exit $code, ${sec}s)"
        exit $code
    }
    Write-Host "    完成: ${sec}s"
}

$lock = if ($Offline) { '--frozen' } else { '--locked' }
$archSw = [System.Diagnostics.Stopwatch]::StartNew()
& (Join-Path $PSScriptRoot 'scripts/architecture.ps1') -Offline:$Offline
$archSw.Stop()
$timings.Add([pscustomobject]@{ Step = '依赖边界检查'; Seconds = [math]::Round($archSw.Elapsed.TotalSeconds, 2) })
Invoke-BuildStep '格式检查' @('fmt', '--all', '--', '--check')
Invoke-BuildStep 'Clippy（全工作区）' @('clippy', '--workspace', '--all-targets', $lock)
Invoke-BuildStep 'Clippy（离线 CLI）' @('clippy', '-p', 'wxlink-cli', '--no-default-features', '--all-targets', $lock)
Invoke-BuildStep 'Clippy（纯离线 GUI）' @('clippy', '-p', 'wxlink-gui', '--no-default-features', '--all-targets', $lock)
Invoke-BuildStep 'Clippy（纯离线 MCP）' @('clippy', '-p', 'wxlink-mcp', '--no-default-features', '--all-targets', $lock)
Invoke-BuildStep 'Clippy（截图 GUI）' @('clippy', '-p', 'wxlink-gui', '--features', 'screenshot', '--all-targets', $lock)
if ($LintOnly) {
    $ciWatch.Stop()
    Write-Host ("静态检查完成，总耗时 {0:F2}s" -f $ciWatch.Elapsed.TotalSeconds)
    return
}

# 离线特性门禁测试：合并已被超集覆盖的独立 check/裸单测（wxlink-message check 并入 test，
# wxlink-engine 裸单测 15 项已全部包含在 --features events 中）。
Invoke-BuildStep '离线单测（wxlink-message）' @('test', '-p', 'wxlink-message', '--no-default-features', $lock)
Invoke-BuildStep '离线单测（wxlink-archive 无 backup）' @('test', '-p', 'wxlink-archive', $lock)
Invoke-BuildStep '离线单测（wxlink-bot）' @('test', '-p', 'wxlink-bot', '--no-default-features', $lock)
Invoke-BuildStep '离线单测（wxlink-engine events）' @('test', '-p', 'wxlink-engine', '--no-default-features', '--features', 'events', $lock)
Invoke-BuildStep '离线单测（wxlink-cli）' @('test', '-p', 'wxlink-cli', '--no-default-features', $lock)
Invoke-BuildStep '离线单测（wxlink-gui）' @('test', '-p', 'wxlink-gui', '--no-default-features', $lock)
Invoke-BuildStep '离线单测（wxlink-mcp）' @('test', '-p', 'wxlink-mcp', '--no-default-features', $lock)
Invoke-BuildStep '默认测试（全工作区，独立临时目录）' @('test', '--workspace', $lock)
if ($Offline) {
    Invoke-BuildStep '依赖门禁（cargo-deny，离线）' @('deny', '--offline', 'check')
} else {
    Invoke-BuildStep '依赖门禁（cargo-deny）' @('deny', 'check')
}
$ciWatch.Stop()
Write-Host ""
Write-Host "=== CI 阶段耗时汇总 ==="
$timings | ForEach-Object { Write-Host ("  {0,6:F2}s  {1}" -f $_.Seconds, $_.Step) }
Write-Host ("总耗时: {0:F2}s" -f $ciWatch.Elapsed.TotalSeconds)
Write-Host '本地 CI 全部通过'
