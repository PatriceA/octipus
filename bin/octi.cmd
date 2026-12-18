@echo off
setlocal enabledelayedexpansion

:: Enable UTF-8 output and ANSI escape sequences
chcp 65001 >nul 2>&1
for /f "tokens=3" %%A in ('reg query "HKCU\Console" /v VirtualTerminalLevel 2^>nul') do set "_VT=%%A"
if not defined _VT (
    reg add "HKCU\Console" /v VirtualTerminalLevel /t REG_DWORD /d 1 /f >nul 2>&1
)
for /f %%E in ('powershell -NoProfile -Command "[char]27"') do set "ESC=%%E"
set "RED=%ESC%[0;31m"
set "GREEN=%ESC%[0;32m"
set "YELLOW=%ESC%[1;33m"
set "BLUE=%ESC%[0;34m"
set "CYAN=%ESC%[0;36m"
set "BOLD=%ESC%[1m"
set "DIM=%ESC%[2m"
set "NC=%ESC%[0m"

:: ─── Octipus CLI (Windows) ────────────────────────────────────────────────
:: The backend is the Rust `octipus.exe` (no Node.js, AGENTS.md D14): this
:: launcher runs `octipus migrate`, `octipus seed` and `octipus serve`, and
:: hands setup, doctor and plugin tooling to it. The backend serves the web
:: app on its own port. Only the optional clients (tui, edit, desktop) use
:: Node.js, as clients.
:: ────────────────────────────────────────────────────────────────────────────

set "SCRIPT_DIR=%~dp0"
for %%I in ("%SCRIPT_DIR%..") do set "PROJECT_DIR=%%~fI"

set "STATE_DIR=%USERPROFILE%\.octipus"
set "PID_FILE_BACKEND=%STATE_DIR%\backend.pid"
set "LOG_FILE=%STATE_DIR%\backend.log"
if not defined LOG_FORMAT set "LOG_FORMAT=pretty"

:: Match the backend's precedence: caller environment, checkout .env, default.
if exist "%PROJECT_DIR%\.env" (
    if not defined API_PORT (
        for /f "tokens=1,* delims==" %%a in ('findstr /b "API_PORT=" "%PROJECT_DIR%\.env" 2^>nul') do set "API_PORT=%%b"
    )
    if not defined API_PORT (
        for /f "tokens=1,* delims==" %%a in ('findstr /b "PORT=" "%PROJECT_DIR%\.env" 2^>nul') do set "API_PORT=%%b"
    )
)
if not defined API_PORT set "API_PORT=3005"
if not defined DESKTOP_DEV_PORT set "DESKTOP_DEV_PORT=3008"

if not exist "%STATE_DIR%" mkdir "%STATE_DIR%"

set "STORAGE_MODE=embedded"
set "DATA_DIR_RESOLVED=%STATE_DIR%\data"
if exist "%PROJECT_DIR%\.env" (
    for /f "tokens=1,* delims==" %%a in ('findstr /b "STORAGE_MODE=" "%PROJECT_DIR%\.env" 2^>nul') do set "STORAGE_MODE=%%b"
    for /f "tokens=1,* delims==" %%a in ('findstr /b "DATA_DIR=" "%PROJECT_DIR%\.env" 2^>nul') do set "DATA_DIR_RESOLVED=%%b"
)
set "DATA_DIR_RESOLVED=!DATA_DIR_RESOLVED:"=!"
if "!DATA_DIR_RESOLVED:~0,1!"=="~" set "DATA_DIR_RESOLVED=%USERPROFILE%!DATA_DIR_RESOLVED:~1!"

:: The backend binary: OCTIPUS_BIN, the checkout's release build, then PATH.
set "OCTIPUS_EXE=%OCTIPUS_BIN%"
if not defined OCTIPUS_EXE if exist "%PROJECT_DIR%\rust\target\release\octipus.exe" set "OCTIPUS_EXE=%PROJECT_DIR%\rust\target\release\octipus.exe"
if not defined OCTIPUS_EXE for /f "delims=" %%P in ('where octipus.exe 2^>nul') do if not defined OCTIPUS_EXE set "OCTIPUS_EXE=%%P"

set "COMMAND=%~1"
if "%COMMAND%"=="" set "COMMAND=help"

if "%COMMAND%"=="setup" goto :cmd_backend
if "%COMMAND%"=="doctor" goto :cmd_backend
if "%COMMAND%"=="plugin" goto :cmd_backend
if "%COMMAND%"=="plugins" goto :cmd_backend
if "%COMMAND%"=="update" goto :cmd_update
if "%COMMAND%"=="start" goto :cmd_start
if "%COMMAND%"=="stop" goto :cmd_stop
if "%COMMAND%"=="restart" goto :cmd_restart
if "%COMMAND%"=="status" goto :cmd_status
if "%COMMAND%"=="logs" goto :cmd_logs
if "%COMMAND%"=="open" goto :cmd_open
if "%COMMAND%"=="web" goto :cmd_open
if "%COMMAND%"=="webui" goto :cmd_open
if "%COMMAND%"=="tui" goto :cmd_tui
if "%COMMAND%"=="edit" goto :cmd_edit
if "%COMMAND%"=="desktop" goto :cmd_desktop
if "%COMMAND%"=="uninstall" goto :cmd_uninstall
if "%COMMAND%"=="help" goto :cmd_help
if "%COMMAND%"=="--help" goto :cmd_help
if "%COMMAND%"=="-h" goto :cmd_help
echo   %RED%x%NC% Unknown command: %COMMAND%
call :cmd_help
exit /b 1

:: ─── Backend subcommands (setup, doctor, plugin) ───────────────────────────
:cmd_backend
call :require_exe || exit /b 1
set "OCTI_USER_CWD=%CD%"
set "_SUB=%COMMAND%"
if "%_SUB%"=="plugins" set "_SUB=plugin"
cd /d "%PROJECT_DIR%"
"%OCTIPUS_EXE%" %_SUB% %2 %3 %4 %5 %6 %7 %8 %9
exit /b %errorlevel%

:cmd_update
powershell -NoProfile -ExecutionPolicy Bypass -File "%PROJECT_DIR%\scripts\update.ps1" %2 %3
exit /b %errorlevel%

:: ─── Helpers ────────────────────────────────────────────────────────────────
:print_banner
echo.
echo   %CYAN%%BOLD%+===================================+
echo   ^|           O C T I P U S           ^|
echo   +===================================+%NC%
echo.
exit /b 0

:require_exe
if defined OCTIPUS_EXE if exist "%OCTIPUS_EXE%" exit /b 0
echo   %RED%x%NC% The octipus backend binary was not found
echo     %DIM%Install with scripts\install.ps1, build it (cd rust ^&^& cargo build --release --bin octipus^), or set OCTIPUS_BIN%NC%
exit /b 1

:check_port
:: errorlevel 0 when something listens on localhost:%1
powershell -NoProfile -Command "try { $c = New-Object Net.Sockets.TcpClient; $c.Connect('localhost', %~1); $c.Close(); exit 0 } catch { exit 1 }" >nul 2>&1
exit /b %errorlevel%

:kill_port
:: Kill only this checkout's processes listening on a given port.
set "_PORT=%~1"
powershell -NoProfile -Command "Get-NetTCPConnection -LocalPort %_PORT% -ErrorAction SilentlyContinue | ForEach-Object { $owner = Get-CimInstance Win32_Process -Filter ('ProcessId = ' + $_.OwningProcess) -ErrorAction SilentlyContinue; if ($owner.CommandLine -and $owner.CommandLine.IndexOf(($env:PROJECT_DIR + [IO.Path]::DirectorySeparatorChar), [StringComparison]::OrdinalIgnoreCase) -ge 0) { Stop-Process -Id $_.OwningProcess -Force -ErrorAction SilentlyContinue } }" >nul 2>&1
exit /b 0

:stop_backend
:: The tracked `octipus serve` and its wrapper, then the embedded Postgres a
:: forced stop leaves behind (`serve` stops it only on a clean shutdown).
if exist "%PID_FILE_BACKEND%" (
    set /p _PID=<"%PID_FILE_BACKEND%"
    if defined _PID taskkill /F /T /PID !_PID! >nul 2>&1
    del "%PID_FILE_BACKEND%" >nul 2>&1
)
powershell -NoProfile -Command "Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object { $_.CommandLine -like '*run_backend.cmd*' -or ($env:OCTIPUS_EXE -and $_.ExecutablePath -eq $env:OCTIPUS_EXE -and $_.CommandLine -like '* serve*') } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }" >nul 2>&1
call :kill_port %API_PORT%
if exist "%DATA_DIR_RESOLVED%\postgres.json" (
    powershell -NoProfile -Command "$i = Get-Content -Raw '%DATA_DIR_RESOLVED%\postgres.json' | ConvertFrom-Json; & (Join-Path $i.binDir 'pg_ctl.exe') stop -D '%DATA_DIR_RESOLVED%\postgres' -m fast" >nul 2>&1
    del "%DATA_DIR_RESOLVED%\postgres.json" >nul 2>&1
)
exit /b 0

:: ─── Start: migrate, seed, serve ───────────────────────────────────────────
:cmd_start
call :print_banner
call :require_exe || exit /b 1
if not exist "%PROJECT_DIR%\.env" (
    echo   %RED%x%NC% No .env yet. Run setup first: octi setup --non-interactive
    exit /b 1
)
set "TARGET=backend"
call :parse_launch_args %~2 %~3 %~4
call :stop_backend
cd /d "%PROJECT_DIR%"
if "!STORAGE_MODE!"=="external" (
    echo   %GREEN%v%NC% External storage %DIM%(DATABASE_URL^)%NC%
) else (
    echo   %GREEN%v%NC% Embedded Postgres %DIM%(!DATA_DIR_RESOLVED!^)%NC%
)
echo   %BLUE%-%NC% Applying migrations and seeds...
"%OCTIPUS_EXE%" migrate >>"%LOG_FILE%" 2>&1 || goto :start_failed
"%OCTIPUS_EXE%" seed >>"%LOG_FILE%" 2>&1 || goto :start_failed
echo   %BLUE%-%NC% Starting backend...
> "%STATE_DIR%\run_backend.cmd" echo @cd /d "%PROJECT_DIR%" ^&^& "%OCTIPUS_EXE%" serve ^>^>"%LOG_FILE%" 2^>^&1
powershell -NoProfile -Command "(Start-Process cmd.exe -ArgumentList '/c \"%STATE_DIR%\run_backend.cmd\"' -WindowStyle Hidden -PassThru).Id | Set-Content -Encoding ascii '%PID_FILE_BACKEND%'"
set "ATTEMPTS=0"
:start_health_loop
if !ATTEMPTS! geq 90 goto :start_health_timeout
curl.exe -sf http://localhost:%API_PORT%/health >nul 2>&1
if not errorlevel 1 goto :start_health_ok
timeout /t 1 /nobreak >nul
set /a ATTEMPTS+=1
goto :start_health_loop

:start_health_ok
set "CLIENT_ARGS="
if "!TARGET!"=="tui" goto :run_tui
if "!TARGET!"=="desktop" goto :run_desktop
if "!TARGET!"=="web" goto :cmd_open
echo.
echo   %GREEN%%BOLD%Octipus backend is running!%NC%
echo.
echo   Web app + API: %CYAN%http://localhost:%API_PORT%%NC%
echo.
echo   octi open   Web app in the browser     octi stop   Stop everything
echo.
exit /b 0

:start_health_timeout
echo   %RED%x%NC% Backend health check timed out (90s^)
echo     %DIM%Check logs: octi logs%NC%
call :stop_backend
exit /b 1

:start_failed
echo   %RED%x%NC% Migrations or seeds failed. Check logs: octi logs
exit /b 1

:parse_launch_args
if "%~1"=="" exit /b 0
if /i "%~1"=="tui" set "TARGET=tui"
if /i "%~1"=="web" set "TARGET=web"
if /i "%~1"=="webui" set "TARGET=web"
if /i "%~1"=="desktop" set "TARGET=desktop"
shift
goto :parse_launch_args

:cmd_stop
call :print_banner
echo   %BLUE%-%NC% Stopping Octipus...
call :stop_backend
echo   %GREEN%v%NC% Octipus stopped
exit /b 0

:cmd_restart
call :stop_backend
goto :cmd_start

:cmd_status
call :print_banner
curl.exe -sf http://localhost:%API_PORT%/health >nul 2>&1
if not errorlevel 1 (
    echo   %GREEN%v%NC% Backend:  running on port %API_PORT% %DIM%(web app on the same port^)%NC%
) else (
    echo   %RED%x%NC% Backend:  not running
)
if "!STORAGE_MODE!"=="external" (
    echo   %GREEN%v%NC% Storage:  external Postgres %DIM%(DATABASE_URL^)%NC%
) else (
    echo   %GREEN%v%NC% Storage:  embedded Postgres %DIM%(!DATA_DIR_RESOLVED!^)%NC%
)
echo   Binary:   %OCTIPUS_EXE%
exit /b 0

:cmd_logs
if exist "%LOG_FILE%" (
    powershell -NoProfile -Command "Get-Content '%LOG_FILE%' -Wait -Tail 50"
) else (
    echo   %RED%x%NC% No log file found. Start Octipus first.
)
exit /b 0

:cmd_open
curl.exe -sf http://localhost:%API_PORT%/health >nul 2>&1
if errorlevel 1 (
    echo   %RED%x%NC% Backend is not running on port %API_PORT%
    echo     %DIM%Start it first: octi start%NC%
    exit /b 1
)
start "" "http://localhost:%API_PORT%"
echo   %GREEN%v%NC% Opening %CYAN%http://localhost:%API_PORT%%NC%
exit /b 0

:: ─── Optional clients (Node.js as a client, never the backend) ─────────────
:cmd_tui
set "CLIENT_ARGS=%2 %3 %4 %5 %6 %7 %8"
:run_tui
call :require_backend || exit /b 1
set "USER_CWD=%CD%"
cd /d "%PROJECT_DIR%"
npm run tui -- --project "%USER_CWD%" !CLIENT_ARGS!
exit /b %errorlevel%

:cmd_edit
call :require_backend || exit /b 1
set "USER_CWD=%CD%"
cd /d "%PROJECT_DIR%"
npm run tui:edit -- --project "%USER_CWD%" %~2 %~3 %~4 %~5 %~6 %~7 %~8
exit /b %errorlevel%

:cmd_desktop
set "CLIENT_ARGS=%~2"
:run_desktop
:: Thin client: connects to a backend you point it at. --build makes a bundle,
:: --stop quits a running one.
if /i "!CLIENT_ARGS!"=="--stop" (
    taskkill /F /IM "Octipus.exe" /T >nul 2>&1
    call :kill_port %DESKTOP_DEV_PORT%
    echo   %GREEN%v%NC% Reaped any running desktop processes.
    exit /b 0
)
where cargo >nul 2>&1 || (
    echo   %RED%x%NC% Rust toolchain not found ^(cargo^) — required to build the desktop app.
    exit /b 1
)
cd /d "%PROJECT_DIR%\web"
if not exist "%PROJECT_DIR%\web\node_modules" call npm install --silent || exit /b 1
taskkill /F /IM "Octipus.exe" /T >nul 2>&1
if /i "!CLIENT_ARGS!"=="--build" (
    npm run tauri:build
    exit /b %errorlevel%
)
npm run tauri:dev
exit /b %errorlevel%

:require_backend
curl.exe -sf http://localhost:%API_PORT%/health >nul 2>&1 && exit /b 0
echo   %RED%x%NC% Backend is not running on port %API_PORT%
echo     %DIM%Start it first: octi start%NC%
exit /b 1

:: ─── Uninstall ──────────────────────────────────────────────────────────────
:cmd_uninstall
set "PURGE=false"
set "ASSUME_YES=false"
set "DRY_RUN=false"
:uninstall_parse
if "%~2"=="" goto :uninstall_parsed
if /i "%~2"=="--purge"   set "PURGE=true"
if /i "%~2"=="--yes"     set "ASSUME_YES=true"
if /i "%~2"=="-y"        set "ASSUME_YES=true"
if /i "%~2"=="--dry-run" set "DRY_RUN=true"
if /i "%~2"=="-n"        set "DRY_RUN=true"
shift
goto :uninstall_parse
:uninstall_parsed
call :print_banner
echo   %BOLD%This will remove Octipus from your system.%NC%
echo   %BLUE%-%NC% Stop the running backend
if "!PURGE!"=="true" (
    echo   %YELLOW%^^!%NC% PURGE: everything under %STATE_DIR% ^(database, vault, secrets^) is %BOLD%permanently deleted%NC%.
) else (
    echo   %BLUE%-%NC% Keep your data: !DATA_DIR_RESOLVED!
    echo   %BLUE%-%NC% Back up secrets to %STATE_DIR%\.env.uninstall-backup
)
if "!DRY_RUN!"=="true" (
    echo   %GREEN%v%NC% Dry run — nothing was changed.
    exit /b 0
)
if "!ASSUME_YES!"=="true" goto :uninstall_execute
set "WORD=uninstall"
if "!PURGE!"=="true" set "WORD=purge"
set "REPLY="
set /p "REPLY=  Type '!WORD!' to confirm: "
if not "!REPLY!"=="!WORD!" (
    echo   %YELLOW%^^!%NC% Aborted — nothing was changed.
    exit /b 1
)
:uninstall_execute
call :stop_backend
if not "!PURGE!"=="true" if exist "%PROJECT_DIR%\.env" copy /y "%PROJECT_DIR%\.env" "%STATE_DIR%\.env.uninstall-backup" >nul 2>&1
if "!PURGE!"=="true" (
    if exist "%STATE_DIR%" rmdir /s /q "%STATE_DIR%"
    echo   %GREEN%v%NC% Removed %STATE_DIR%
    exit /b 0
)
:: Only the installer-managed checkout is deleted; a dev clone stays.
if /i "%PROJECT_DIR%"=="%STATE_DIR%\app" rmdir /s /q "%PROJECT_DIR%"
for %%F in (octi.cmd octipus.exe octipus-mcp.exe) do if exist "%STATE_DIR%\bin\%%F" del "%STATE_DIR%\bin\%%F" >nul 2>&1
if exist "%LOG_FILE%" del "%LOG_FILE%" >nul 2>&1
echo   %GREEN%v%NC% Octipus uninstalled — data kept in !DATA_DIR_RESOLVED!
exit /b 0

:cmd_help
call :print_banner
echo   %BOLD%Usage:%NC% octi ^<command^> [options]
echo.
echo   %BOLD%Backend%NC% %DIM%(octipus.exe, no Node.js^):%NC%
echo     setup [--non-interactive]  First-run setup ^(OCTIPUS_SETUP_* variables^)
echo     start [client]   Migrate, seed and start the backend; attach a client if named
echo     restart [client] Stop, then start again
echo     stop             Stop the backend
echo     status           Show running state
echo     doctor [--json]  Environment health checks
echo     plugin ...       Plugin tooling
echo     logs             Tail backend logs
echo     update [-DryRun] Fast-forward, rebuild, migrate ^(scripts\update.ps1^)
echo     uninstall        Remove Octipus ^(keeps data; --purge wipes everything^)
echo.
echo   %BOLD%Clients%NC% %DIM%(optional; tui, edit and desktop need Node.js as clients^):%NC%
echo     open             Web app in the browser ^(served by the backend^)
echo     tui              Terminal chat
echo     edit             TUI editor
echo     desktop [--build^|--stop]  Desktop app
echo.
exit /b 0
