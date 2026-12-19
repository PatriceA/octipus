# Octipus installer for Windows PowerShell 5.1+ / PowerShell 7.
#
# The Rust backend (AGENTS.md D14) runs on Linux and macOS only: its shell
# sandbox, egress proxy and CLI agent workers use Unix sockets, signals and
# permissions, and the embedded Postgres bundle is built for Linux x86_64.
# On Windows, Octipus runs inside WSL2 or Docker (user decision, 18 Dec 2026;
# docs/plans/octipus-known-issues.md #89). This script stops and says how.
param([Parameter(ValueFromRemainingArguments)][string[]]$Rest)
Write-Host 'Octipus does not run natively on Windows. Install it in one of these ways:'
Write-Host ''
Write-Host '  WSL2 (recommended):'
Write-Host '    wsl --install        # once, then reboot and open the Ubuntu shell'
Write-Host '    curl -fsSL https://raw.githubusercontent.com/PatriceA/octipus/main/scripts/install.sh | bash -s -- --quick'
Write-Host '    Then open http://localhost:3005 in your Windows browser.'
Write-Host ''
Write-Host '  Docker Desktop (WSL2 backend): clone the repository and run, in WSL or Git Bash:'
Write-Host '    bash scripts/install-docker.sh'
Write-Host ''
Write-Host 'Details: docs/INSTALLATION.md'
exit 1
