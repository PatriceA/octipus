# Octipus installer for Windows PowerShell 5.1+ / PowerShell 7 (Rust backend,
# no Node.js — AGENTS.md D14).
# Run: & ([scriptblock]::Create((irm https://raw.githubusercontent.com/PatriceA/octipus/main/scripts/install.ps1)))
# Same steps as install.sh: clone or fast-forward, `cargo build --release` of
# octipus.exe + octipus-mcp.exe, prebuilt web app (OCTIPUS_WEB_DIST: directory
# or .zip/.tar.gz path/URL), `octipus setup --non-interactive` (writes .env,
# migrates, seeds, creates the admin), then optionally `octi start`.
# Storage: an external PostgreSQL 18 with pgvector (OCTIPUS_SETUP_DATABASE_URL,
# asked for when unset). The embedded Postgres bundle (decision D1) is built
# for Linux x86_64 only, so embedded storage is refused here.
# Flags: -Quick (defaults, asks only for the admin and the database, then starts),
# -NonInteractive, -SkipSetup, -Start, -Desktop (prints the desktop client's
# prerequisites; the tui/edit/desktop clients need Node.js as clients).
param([switch]$Quick, [switch]$NonInteractive, [switch]$SkipSetup, [switch]$Start, [switch]$Desktop)
$ErrorActionPreference = 'Stop'
$RepoUrl = if ($env:OCTIPUS_REPO) { $env:OCTIPUS_REPO } else { 'https://github.com/PatriceA/octipus.git' }
$Branch = if ($env:OCTIPUS_BRANCH) { $env:OCTIPUS_BRANCH } else { 'main' }
$InstallDir = if ($env:OCTIPUS_INSTALL_DIR) { $env:OCTIPUS_INSTALL_DIR } else { Join-Path $env:USERPROFILE '.octipus\app' }
$BinDir = if ($env:OCTIPUS_BIN_DIR) { $env:OCTIPUS_BIN_DIR } else { Join-Path $env:USERPROFILE '.octipus\bin' }
if ($Quick) { $Start = $true }
if ($env:OCTIPUS_SETUP_STORAGE -and $env:OCTIPUS_SETUP_STORAGE -ne 'external') {
    throw 'Embedded storage is not available on Windows (the bundled Postgres is built for Linux x86_64 only). Unset OCTIPUS_SETUP_STORAGE and set OCTIPUS_SETUP_DATABASE_URL to a PostgreSQL 18 database with pgvector.'
}
if ($env:CI) { $NonInteractive = $true }

# Native command failures do not throw on Windows PowerShell. Check every exit.
function Run-Native([string]$Program, [string[]]$Arguments) {
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Program failed (exit $LASTEXITCODE). Installation stopped." }
}
# curl.exe: the octi.cmd launcher uses it for health checks (Windows 10 1803+).
foreach ($tool in @('git', 'cargo', 'curl.exe')) {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
        throw "$tool is required. Install Git for Windows and the Rust toolchain (https://rustup.rs), reopen PowerShell, then retry."
    }
}
# The admin account stays out of the environment while Git and Cargo run
# (their hooks and build scripts would inherit it); only setup gets it.
$AdminUser = $env:OCTIPUS_SETUP_ADMIN_USER
$AdminPass = $env:OCTIPUS_SETUP_ADMIN_PASS
$DatabaseUrl = $env:OCTIPUS_SETUP_DATABASE_URL
Remove-Item Env:OCTIPUS_SETUP_ADMIN_USER, Env:OCTIPUS_SETUP_ADMIN_PASS, Env:OCTIPUS_SETUP_DATABASE_URL -ErrorAction SilentlyContinue
if (-not $SkipSetup -and -not ($AdminUser -and $AdminPass)) {
    if ($NonInteractive -or [Console]::IsInputRedirected) {
        throw 'Set OCTIPUS_SETUP_ADMIN_USER and OCTIPUS_SETUP_ADMIN_PASS, or use -SkipSetup.'
    }
    $AdminUser = Read-Host 'Admin username'
    $secure = Read-Host 'Admin password' -AsSecureString
    $bstr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure)
    try { $AdminPass = [Runtime.InteropServices.Marshal]::PtrToStringBSTR($bstr) }
    finally { [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr) }
}
if (-not $SkipSetup -and -not (Test-Path (Join-Path $InstallDir '.env')) -and -not $DatabaseUrl) {
    if ($NonInteractive -or [Console]::IsInputRedirected) {
        throw 'Set OCTIPUS_SETUP_DATABASE_URL (PostgreSQL 18 with pgvector), or use -SkipSetup.'
    }
    $DatabaseUrl = Read-Host 'PostgreSQL URL (postgresql://user:password@host:5432/octipus)'
}

if (Test-Path (Join-Path $InstallDir '.git')) {
    $dirty = & git -C $InstallDir status --porcelain --untracked-files=no
    if ($LASTEXITCODE -ne 0 -or $dirty) { throw 'Existing checkout has local changes. Commit or stash them before updating.' }
    Run-Native git @('-C', $InstallDir, 'fetch', 'origin', $Branch)
    Run-Native git @('-C', $InstallDir, 'checkout', $Branch)
    Run-Native git @('-C', $InstallDir, 'pull', '--ff-only', 'origin', $Branch)
} else {
    New-Item -ItemType Directory -Force -Path (Split-Path $InstallDir -Parent) | Out-Null
    Run-Native git @('clone', '--branch', $Branch, '--depth', '1', $RepoUrl, $InstallDir)
}
Push-Location $InstallDir
try {
    $BackupEnv = Join-Path $env:USERPROFILE '.octipus\.env.uninstall-backup'
    if ((Test-Path $BackupEnv) -and -not (Test-Path '.env')) { Copy-Item $BackupEnv '.env' }

    Write-Host 'Building the backend (cargo build --release; the first build takes a while)...'
    Push-Location rust
    try { Run-Native cargo @('build', '--release', '--locked', '--bin', 'octipus', '--bin', 'octipus-mcp') } finally { Pop-Location }
    $target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $InstallDir 'rust\target' }
    New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
    foreach ($b in @('octipus.exe', 'octipus-mcp.exe')) {
        Copy-Item -Force (Join-Path $target "release\$b") (Join-Path $BinDir $b)
    }
    $Octipus = Join-Path $BinDir 'octipus.exe'
    $env:OCTIPUS_BIN = $Octipus

    if ($env:OCTIPUS_WEB_DIST) {
        $staging = Join-Path $InstallDir 'web\dist.new'
        Remove-Item -Recurse -Force $staging -ErrorAction SilentlyContinue
        New-Item -ItemType Directory -Force -Path $staging | Out-Null
        $source = $env:OCTIPUS_WEB_DIST
        if ($source -match '^https?://') {
            $download = Join-Path $staging ('web' + [IO.Path]::GetExtension(([uri]$source).AbsolutePath))
            if ($source -match '\.(tar\.gz|tgz)$') { $download = Join-Path $staging 'web.tar.gz' }
            Invoke-WebRequest $source -OutFile $download
            $source = $download
        }
        if ($source -match '\.zip$') { Expand-Archive -Force $source $staging }
        elseif ($source -match '\.(tar\.gz|tgz)$') { Run-Native tar.exe @('-xzf', $source, '-C', $staging) }
        else { Copy-Item -Recurse -Force (Join-Path $source '*') $staging }
        $root = if (Test-Path (Join-Path $staging 'index.html')) { $staging } else { Join-Path $staging 'dist' }
        if (-not (Test-Path (Join-Path $root 'index.html'))) { throw 'OCTIPUS_WEB_DIST has no index.html.' }
        Remove-Item -Recurse -Force 'web\dist' -ErrorAction SilentlyContinue
        Move-Item $root 'web\dist'
        Remove-Item -Recurse -Force $staging -ErrorAction SilentlyContinue
        Write-Host "Web app installed in $InstallDir\web\dist"
    } elseif (-not (Test-Path 'web\dist\index.html')) {
        Write-Warning 'No prebuilt web app: the backend serves the API only. Set OCTIPUS_WEB_DIST and re-run.'
    }

    # A .cmd shim requires neither administrator privileges nor symlink support.
    # OEM encoding: cmd.exe reads the console code page, so a user profile path
    # with accented characters survives.
    $launcher = Join-Path $InstallDir 'bin\octi.cmd'
    Set-Content -Encoding OEM -Path (Join-Path $BinDir 'octi.cmd') -Value "@echo off`r`nset `"OCTIPUS_BIN=$Octipus`"`r`ncall `"$launcher`" %*`r`nexit /b %errorlevel%"
    $UserPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (($UserPath -split ';') -notcontains $BinDir) {
        [Environment]::SetEnvironmentVariable('Path', "$BinDir;$UserPath", 'User')
    }
    $env:PATH = "$BinDir;$env:PATH"
    if ($Desktop) {
        Write-Host 'Desktop client prerequisites (optional client, installed separately on Windows):'
        Write-Host '  - Microsoft Edge WebView2 runtime (bundled with Windows 11)'
        Write-Host '  - Visual Studio Build Tools with the "Desktop development with C++" workload'
        Write-Host '  - Node.js, for building the desktop client only'
        Write-Host 'Then: octi desktop'
    }
    if (-not $SkipSetup) {
        $env:OCTIPUS_SETUP_ADMIN_USER = $AdminUser
        $env:OCTIPUS_SETUP_ADMIN_PASS = $AdminPass
        $env:OCTIPUS_SETUP_STORAGE = 'external'
        if ($DatabaseUrl) { $env:OCTIPUS_SETUP_DATABASE_URL = $DatabaseUrl }
        try { Run-Native $Octipus @('setup', '--non-interactive') }
        finally { Remove-Item Env:OCTIPUS_SETUP_ADMIN_USER, Env:OCTIPUS_SETUP_ADMIN_PASS, Env:OCTIPUS_SETUP_DATABASE_URL -ErrorAction SilentlyContinue }
    } elseif (Test-Path '.env') {
        Run-Native $Octipus @('migrate')
        Run-Native $Octipus @('seed')
    }
    if ($Start) {
        if (-not (Test-Path '.env')) { throw 'Run setup before starting Octipus.' }
        Run-Native $launcher @('start')
    }
    Write-Host "Installed at $InstallDir. CLI: $BinDir\octi.cmd"
    Write-Host 'Open a new terminal to pick up the PATH change, or use the absolute path above now.'
    Write-Host 'Next: octi start, then open http://localhost:3005 (the backend serves the web app).'
} finally { Pop-Location }
