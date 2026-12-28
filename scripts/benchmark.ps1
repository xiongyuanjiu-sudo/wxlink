# 测量已提交版本。使用干净副本，避免清空开发者的 target 或触碰本地配置。
#Requires -Version 7.0
$ErrorActionPreference = 'Stop'
$temp = Join-Path ([IO.Path]::GetTempPath()) ("wxlink-bench-" + [guid]::NewGuid().ToString('N'))
$oldTarget = $env:CARGO_TARGET_DIR

function Measure-Build([string]$Label, [string[]]$CargoArgs) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    & .\build.bat @CargoArgs
    if ($LASTEXITCODE) { throw "$Label 失败：$LASTEXITCODE" }
    '{0}: {1:N2} s' -f $Label, $timer.Elapsed.TotalSeconds
}

New-Item -ItemType Directory -Path $temp | Out-Null
Push-Location "$PSScriptRoot/.."
try {
    $revision = git rev-parse --verify HEAD
    if ($LASTEXITCODE) { throw '需要 Git 工作树' }
    Write-Host "Git: $revision（不包含未提交改动）"
    git archive --format=zip -o "$temp/source.zip" $revision
    if ($LASTEXITCODE) { throw '导出源码失败' }
    [IO.Compression.ZipFile]::ExtractToDirectory("$temp/source.zip", "$temp/source")
    Set-Location "$temp/source"
    $env:CARGO_TARGET_DIR = "$temp/target"
    $check = @('check', '--workspace', '--all-targets', '--frozen')
    Measure-Build '空 target 检查' $check
    Measure-Build '无改动检查' $check
    Measure-Build '空 release 构建' @('build', '--release', '--workspace', '--frozen')
    # 只在临时副本触发 CLI 源文件变更；不改应用逻辑。
    Add-Content -LiteralPath crates/wxlink-cli/src/main.rs -Value '// benchmark'
    Measure-Build 'CLI 注释变更后检查' $check
    Get-ChildItem "$env:CARGO_TARGET_DIR/release" -File |
        Where-Object Extension -in '.exe', '.dll' | Sort-Object Name | Select-Object Name, Length
} finally {
    Pop-Location
    $env:CARGO_TARGET_DIR = $oldTarget
    Remove-Item -LiteralPath $temp -Recurse -Force
}
