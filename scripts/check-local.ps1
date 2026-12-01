<#
.SYNOPSIS
    Full local pre-push verification suite for remote-harness-mcp-rs.
.DESCRIPTION
    Runs formatting, clippy, Windows workspace tests, and WSL2 Debian13Store
    Linux clippy + Xvfb/openbox WM tests. Exits non-zero if any step fails.
#>
param(
    [switch]$FailFast
)

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $repoRoot

try {
    # Ensure cargo is on PATH and temp files stay on D: inside repo target\tmp
    $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
    if (Test-Path $cargoBin) {
        $env:PATH = "$cargoBin;$env:PATH"
    }

    $localTmp = Join-Path $repoRoot "target\tmp"
    New-Item -ItemType Directory -Force -Path $localTmp | Out-Null
    $env:TMP = $localTmp
    $env:TEMP = $localTmp

    # Convert Windows repo path (e.g. D:\MyProjects\...) to WSL /mnt/<drive>/...
    $wslRepo = $repoRoot -replace '\\', '/'
    if ($wslRepo -match '^([A-Za-z]):/(.*)$') {
        $wslRepo = "/mnt/$($Matches[1].ToLower())/$($Matches[2])"
    }

    $results = New-Object System.Collections.Generic.List[object]
    $overallFailed = $false

    function Invoke-CheckStep {
        param(
            [string]$Name,
            [scriptblock]$Action
        )

        Write-Host ""
        Write-Host "============================================================" -ForegroundColor Cyan
        Write-Host "[STEP] $Name" -ForegroundColor Cyan
        Write-Host "============================================================" -ForegroundColor Cyan

        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        $exitCode = 0
        try {
            $global:LASTEXITCODE = 0
            & $Action
            if ($LASTEXITCODE -ne 0) {
                $exitCode = $LASTEXITCODE
            }
        } catch {
            Write-Host "[ERROR] $($_.Exception.Message)" -ForegroundColor Red
            $exitCode = if ($LASTEXITCODE -and $LASTEXITCODE -ne 0) { $LASTEXITCODE } else { 1 }
        }
        $sw.Stop()

        $passed = ($exitCode -eq 0)
        $statusText = if ($passed) { "PASS" } else { "FAIL (exit $exitCode)" }
        $color = if ($passed) { "Green" } else { "Red" }
        Write-Host "[RESULT] $Name -> $statusText ($([math]::Round($sw.Elapsed.TotalSeconds, 1))s)" -ForegroundColor $color

        $results.Add([PSCustomObject]@{
            Step     = $Name
            Status   = $statusText
            Passed   = $passed
            Duration = "$([math]::Round($sw.Elapsed.TotalSeconds, 1))s"
        })

        if (-not $passed) {
            $script:overallFailed = $true
            if ($FailFast) {
                throw "Stopping early (-FailFast) due to failure in: $Name"
            }
        }
    }

    Invoke-CheckStep -Name "Rust format check (cargo fmt --all -- --check)" -Action {
        cargo fmt --all -- --check
    }

    Invoke-CheckStep -Name "Windows clippy (cargo clippy --workspace --all-targets -- -D warnings)" -Action {
        cargo clippy --workspace --all-targets -- -D warnings
    }

    Invoke-CheckStep -Name "Windows tests (cargo test --workspace)" -Action {
        cargo test --workspace
    }

    Invoke-CheckStep -Name "WSL2 Debian13Store clippy (rhm-core)" -Action {
        $wslCmd = "export PATH=`"/root/.cargo/bin:`$PATH`"; export CARGO_TARGET_DIR=`"/tmp/rhm-linux-target`"; cd '$wslRepo' && cargo clippy -p rhm-core --all-targets -- -D warnings"
        wsl -d Debian13Store -- bash -lc $wslCmd
    }

    Invoke-CheckStep -Name "WSL2 Debian13Store live Xvfb/openbox WM tests (scripts/test-wsl-wm.sh)" -Action {
        $wslCmd = "cd '$wslRepo' && bash scripts/test-wsl-wm.sh"
        wsl -d Debian13Store -- bash -lc $wslCmd
    }

    Write-Host ""
    Write-Host "==================== LOCAL CHECK SUMMARY ====================" -ForegroundColor Cyan
    foreach ($r in $results) {
        $c = if ($r.Passed) { "Green" } else { "Red" }
        Write-Host ("  [{0,-18}] {1} ({2})" -f $r.Status, $r.Step, $r.Duration) -ForegroundColor $c
    }
    Write-Host "=============================================================" -ForegroundColor Cyan

    if ($overallFailed) {
        Write-Host "LOCAL CHECK FAILED." -ForegroundColor Red
        exit 1
    }

    Write-Host "ALL LOCAL CHECKS PASSED." -ForegroundColor Green
    exit 0
} catch {
    if ($results.Count -gt 0) {
        Write-Host ""
        Write-Host "==================== LOCAL CHECK SUMMARY ====================" -ForegroundColor Cyan
        foreach ($r in $results) {
            $c = if ($r.Passed) { "Green" } else { "Red" }
            Write-Host ("  [{0,-18}] {1} ({2})" -f $r.Status, $r.Step, $r.Duration) -ForegroundColor $c
        }
        Write-Host "=============================================================" -ForegroundColor Cyan
    }
    Write-Host "LOCAL CHECK FAILED: $($_.Exception.Message)" -ForegroundColor Red
    exit 1
} finally {
    Pop-Location
}
