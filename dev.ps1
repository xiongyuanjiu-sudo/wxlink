#Requires -Version 7.0
param(
    [Parameter(Position=0)]
    [ValidateSet('setup', 'check', 'test', 'lint', 'ci', 'release', 'inventory', 'benchmark')]
    [string]$Task = 'check',
    [switch]$Offline
)

$ErrorActionPreference = 'Stop'
$lock = if ($Offline) { '--frozen' } else { '--locked' }
Push-Location $PSScriptRoot
try {
    switch ($Task) {
        setup {
            if ($Offline) { throw 'setup 需要下载工具；离线验证请用 ci -Offline' }
            & .\build.bat tools
            if ($LASTEXITCODE) { throw '请检查 Rustup、MSVC C++ Build Tools 和 Windows SDK' }
            $cargoHome = $env:CARGO_HOME ?? "$HOME/.cargo"
            & "$cargoHome/bin/rustup.exe" toolchain install --no-self-update --no-update
            if ($LASTEXITCODE) { exit $LASTEXITCODE }
            $denyVersion = '0.22.3'
            $deny = "$cargoHome/bin/cargo-deny.exe"
            if (!(Test-Path $deny) -or (& $deny --version) -ne "cargo-deny $denyVersion") {
                & .\build.bat install cargo-deny --version $denyVersion --locked
                if ($LASTEXITCODE) { exit $LASTEXITCODE }
            }
            & .\build.bat --version
        }
        check   { & .\build.bat check --workspace --all-targets $lock }
        test    { & .\build.bat test --workspace $lock }
        lint      { & .\ci.ps1 -LintOnly -Offline:$Offline }
        ci        { & .\ci.ps1 -Offline:$Offline }
        release   { & .\build.bat build --workspace --release $lock }
        inventory { & .\scripts\inventory.ps1 }
        benchmark { & .\scripts\benchmark.ps1 }
    }
    exit $LASTEXITCODE
} finally {
    Pop-Location
}
