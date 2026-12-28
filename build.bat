@echo off
REM wxlink build launcher - sets up MSVC + cargo env
setlocal
if not defined CARGO_HOME set "CARGO_HOME=%USERPROFILE%\.cargo"
set "PATH=%CARGO_HOME%\bin;%PATH%"
cd /d "%~dp0"
REM Toolchain installation belongs to dev.ps1 setup, including for offline builds.
set "RUSTUP_AUTO_INSTALL=0"
REM Fast path: commands that never invoke the MSVC linker skip vswhere/vcvars64 entirely.
if /i "%~1"=="metadata" goto :fast_meta
if /i "%~1"=="tree" goto :fast_meta
if /i "%~1"=="pkgid" goto :fast_meta
if /i "%~1"=="locate-project" goto :fast_meta
if /i "%~1"=="fmt" goto :fast_meta
if /i "%~1"=="deny" goto :fast_meta

set "VCVARS="
set "VSWHERE=%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe"
if not exist "%VSWHERE%" goto :try_buildtools
for /f "usebackq tokens=*" %%i in (`"%VSWHERE%" -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath`) do if exist "%%i\VC\Auxiliary\Build\vcvars64.bat" set "VCVARS=%%i\VC\Auxiliary\Build\vcvars64.bat"
:try_buildtools
if defined VCVARS goto :have_vcvars
if exist "%ProgramFiles(x86)%\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat" set "VCVARS=%ProgramFiles(x86)%\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
:have_vcvars
REM If vcvars64 is absent (e.g. already inside a developer prompt), keep the current PATH.
if defined VCVARS call "%VCVARS%" >nul 2>&1
if /i "%~1"=="tools" goto :tools

REM Reproducible builds: strip machine-specific absolute paths from panic/debug strings.
REM CARGO_ENCODED_RUSTFLAGS uses 0x1F (the control char between flags below) because
REM plain RUSTFLAGS splits on spaces and the workspace path may contain spaces.
for %%i in ("%~dp0.") do set "WXLINK_ROOT=%%~fi"
if "%WXLINK_ROOT:~-1%"=="\" set "WXLINK_ROOT=%WXLINK_ROOT:~0,-1%"
for %%i in ("%WXLINK_ROOT%\target") do set "WXLINK_TARGET=%%~fi"
if defined CARGO_TARGET_DIR for %%i in ("%CARGO_TARGET_DIR%") do set "WXLINK_TARGET=%%~fi"
if "%WXLINK_TARGET:~-1%"=="\" set "WXLINK_TARGET=%WXLINK_TARGET:~0,-1%"
for %%i in ("%CARGO_HOME%") do set "WXLINK_CARGO_HOME=%%~fi"
if "%WXLINK_CARGO_HOME:~-1%"=="\" set "WXLINK_CARGO_HOME=%WXLINK_CARGO_HOME:~0,-1%"
REM -C target-feature=+crt-static mirrors .cargo/config.toml (encoded flags override config).
set "WXLINK_FLAGS=-Ctarget-feature=+crt-static--remap-path-prefix=%WXLINK_ROOT%=.--remap-path-prefix=%WXLINK_TARGET%=target--remap-path-prefix=%WXLINK_CARGO_HOME%=cargo"
for /d %%d in ("%WXLINK_CARGO_HOME%\registry\src\*") do call :add_registry_remap "%%~d"
set "CARGO_ENCODED_RUSTFLAGS=%WXLINK_FLAGS%"

REM Tests share fixed filenames with running clients. Scope TEMP to this invocation.
if /i not "%~1"=="test" if /i "%~2"=="test" >&2 echo 错误：请把 test 放在第一个参数（例如 build.bat test --workspace），否则测试会绕过临时目录隔离。
if /i not "%~1"=="test" if /i "%~2"=="test" exit /b 2
if /i "%~1"=="test" goto :test
cargo %*
exit /b %ERRORLEVEL%

:tools
for %%i in (cl.exe link.exe rc.exe rustup.exe cargo.exe) do (
    where %%i || exit /b 1
)
exit /b 0

:test
set "TEST_ROOT=%TEMP%\wxlink-tests-%RANDOM%-%RANDOM%"
mkdir "%TEST_ROOT%" || exit /b 1
set "TEMP=%TEST_ROOT%"
set "TMP=%TEST_ROOT%"
set "WXLINK_RATE_LIMIT=%TEST_ROOT%\rate-limit.toml"
set "WXLINK_SHARED_STATE_DIR=%TEST_ROOT%\shared-state"
set "WXLINK_TEST_PIPE=\\.\pipe\wxlink-test-%RANDOM%-%RANDOM%"
cargo %*
set "TEST_RESULT=%ERRORLEVEL%"
REM 测试子进程可能短暂占用句柄，重试清理临时目录但不覆盖 cargo test 原始退出码。
for /l %%i in (1,1,5) do (
    if exist "%TEST_ROOT%" rmdir /s /q "%TEST_ROOT%" >nul 2>&1
    if exist "%TEST_ROOT%" ping -n 2 127.0.0.1 >nul
)
if exist "%TEST_ROOT%" >&2 echo 警告：测试临时目录清理失败，可稍后手动删除 %TEST_ROOT%
exit /b %TEST_RESULT%

:add_registry_remap
set "WXLINK_FLAGS=%WXLINK_FLAGS%--remap-path-prefix=%~1=cargo"
exit /b 0

:fast_meta
cargo %*
exit /b %ERRORLEVEL%
