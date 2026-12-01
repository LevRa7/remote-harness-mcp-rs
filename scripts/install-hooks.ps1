<#
.SYNOPSIS
    Installs the local git pre-push hook for remote-harness-mcp-rs.
.DESCRIPTION
    Writes .git/hooks/pre-push so that every `git push` runs scripts/check-local.ps1
    unless RHM_SKIP_LOCAL_CHECK=1 is set in the environment.
#>
$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
$hooksDir = Join-Path $repoRoot ".git\hooks"
if (-not (Test-Path $hooksDir)) {
    throw "Git hooks directory not found at: $hooksDir"
}

$hookPath = Join-Path $hooksDir "pre-push"
$hookContent = @'
#!/usr/bin/env sh
set -e

if [ "${RHM_SKIP_LOCAL_CHECK:-0}" = "1" ]; then
    echo "[pre-push] Skipping local checks because RHM_SKIP_LOCAL_CHECK=1"
    exit 0
fi

REPO_ROOT="$(git rev-parse --show-toplevel)"
echo "[pre-push] Running local verification suite (set RHM_SKIP_LOCAL_CHECK=1 to bypass)..."
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$REPO_ROOT/scripts/check-local.ps1"
'@

# Always write LF line endings and UTF-8 without BOM for Git Bash sh compatibility
$normalized = $hookContent -replace "`r`n", "`n"
$utf8NoBom = New-Object System.Text.UTF8Encoding $false
[System.IO.File]::WriteAllText($hookPath, $normalized, $utf8NoBom)

Write-Host "Installed pre-push hook at: $hookPath" -ForegroundColor Green
Write-Host "Bypass escape hatch: RHM_SKIP_LOCAL_CHECK=1 git push" -ForegroundColor Yellow
