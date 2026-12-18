# `octi update` on Windows: the steps of scripts/update.sh without Node.js
# (AGENTS.md D14) — fast-forward, rebuild octipus.exe + octipus-mcp.exe,
# replace the copies scripts/install.ps1 put on PATH, stop the backend,
# migrate, seed, and start it again if it was running.
#   scripts\update.ps1 [-DryRun]    -DryRun prints the steps, changes nothing
param([switch]$DryRun, [Parameter(ValueFromRemainingArguments)][string[]]$Rest)
$ErrorActionPreference = 'Stop'
if ($Rest -contains '--dry-run') { $DryRun = $true }
if ($Rest | Where-Object { $_ -ne '--dry-run' }) { Write-Error 'Usage: octi update [-DryRun]'; exit 2 }
$root = Split-Path $PSScriptRoot -Parent
function Run([string]$Program, [string[]]$Arguments) {
    Write-Host "> $Program $($Arguments -join ' ')"
    if ($DryRun) { return }
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Program failed (exit $LASTEXITCODE); update stopped." }
}
try {
    if (-not (Test-Path (Join-Path $root '.git'))) { throw 'This installation is not a Git checkout. Update it with its original installer.' }
    $branch = & git -C $root symbolic-ref --quiet --short HEAD
    if ($LASTEXITCODE -ne 0) { throw 'Checkout is on a detached HEAD.' }
    $upstream = & git -C $root rev-parse --abbrev-ref '@{upstream}' 2>$null
    if ($LASTEXITCODE -ne 0) { throw "Branch $branch has no upstream." }
    Write-Host "Repository installation: $root"
    Write-Host "Updating $branch from $upstream."
    if (-not $DryRun -and (& git -C $root status --porcelain --untracked-files=no)) {
        throw 'Checkout has local changes. Commit or stash them before updating.'
    }
    $binDir = if ($env:OCTIPUS_BIN_DIR) { $env:OCTIPUS_BIN_DIR } else { Join-Path $env:USERPROFILE '.octipus\bin' }
    $target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root 'rust\target' }
    $octipus = Join-Path $target 'release\octipus.exe'
    $launcher = Join-Path $root 'bin\octi.cmd'
    $wasRunning = $false
    try { $wasRunning = (Invoke-WebRequest -UseBasicParsing -TimeoutSec 2 "http://localhost:$(if ($env:API_PORT) { $env:API_PORT } else { 3005 })/health").StatusCode -eq 200 } catch {}

    Run git @('-C', $root, 'pull', '--ff-only')
    Push-Location (Join-Path $root 'rust')
    try { Run cargo @('build', '--release', '--locked', '--bin', 'octipus', '--bin', 'octipus-mcp') } finally { Pop-Location }
    # The running backend locks its executable and holds the embedded database.
    if ($wasRunning) { Run $launcher @('stop') }
    foreach ($b in @('octipus.exe', 'octipus-mcp.exe')) {
        if (Test-Path (Join-Path $binDir $b)) {
            Write-Host "> copy $b -> $binDir"
            if (-not $DryRun) { Copy-Item -Force (Join-Path $target "release\$b") (Join-Path $binDir $b) }
        }
    }
    Push-Location $root
    try {
        Run $octipus @('migrate')
        Run $octipus @('seed')
    } finally { Pop-Location }
    if ($wasRunning) { Run $launcher @('start') }
    if ($DryRun) { Write-Host 'Preview only; no changes made.' }
    elseif ($wasRunning) { Write-Host 'Update complete; the backend was restarted.' }
    else { Write-Host 'Update complete. Run octi start to start it.' }
} catch { Write-Error "octi update: $($_.Exception.Message)"; exit 1 }
