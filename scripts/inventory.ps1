# 只统计 Git 跟踪的 Rust 文件，避免把本地运行数据、target 生成物算进基线。
$ErrorActionPreference = 'Stop'
Push-Location "$PSScriptRoot/.."
try {
    $metadata = & .\build.bat metadata --format-version 1 --no-deps --frozen
    if ($LASTEXITCODE) { throw '无法读取 workspace 元数据' }
    $packages = ($metadata | ConvertFrom-Json).packages
    $paths = git -c core.quotepath=false ls-files -- 'crates/*.rs'
    if ($LASTEXITCODE) { throw '无法读取 Git 文件列表' }
    $files = foreach ($path in $paths) {
        [pscustomobject]@{
            Crate = $path.Split('/')[1]
            Path = $path
            Lines = [IO.File]::ReadAllLines((Resolve-Path -LiteralPath $path).Path).Length
        }
    }
    $rows = foreach ($pkg in $packages) {
        $src = @($files | Where-Object Crate -eq $pkg.name)
        [pscustomobject]@{
            Crate = $pkg.name
            Files = $src.Count
            Lines = ($src | Measure-Object Lines -Sum).Sum
            External = @($pkg.dependencies | Where-Object { !$_.path } | Sort-Object name -Unique).Count
            Internal = ($pkg.dependencies | Where-Object path | ForEach-Object name) -join ', '
        }
    }
    $rows | Sort-Object Lines -Descending | Format-Table -AutoSize
    $files | Where-Object Lines -gt 1000 | Sort-Object Lines -Descending | Format-Table Lines, Path
    'Rust: {0} files, {1} lines; unique direct external dependencies: {2}' -f $files.Count,
        ($files | Measure-Object Lines -Sum).Sum, @($packages.dependencies | Where-Object { !$_.path } | Sort-Object name -Unique).Count
} finally {
    Pop-Location
}
