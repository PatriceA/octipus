# `octi update` on Windows. Octipus runs inside WSL2 or Docker on Windows
# (docs/plans/octipus-known-issues.md #89): update it there with `octi update`
# (WSL2) or `git pull` plus `docker compose up -d --build` (Docker).
param([Parameter(ValueFromRemainingArguments)][string[]]$Rest)
Write-Host 'Octipus does not run natively on Windows. Update it where it runs:'
Write-Host '  WSL2:   wsl -- octi update'
Write-Host '  Docker: git pull, then docker compose --env-file .env.compose up -d --build'
exit 1
