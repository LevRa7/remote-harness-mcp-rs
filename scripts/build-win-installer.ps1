<#
.SYNOPSIS
    Builds and packages the Remote Harness MCP Windows GUI Installer bundle.
.DESCRIPTION
    Builds rhm-node, rhm-desktop (if present in crates/), and rhm-installer in release mode,
    stages the resulting binaries (plus tsfunnel.dll if built) into dist/windows/,
    and produces a distributable ZIP archive with SHA256 checksums.
#>
param(
    [switch]$SkipNodeBuild,
    [switch]$NoZip
)

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $repoRoot

try {
    $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
    if (Test-Path $cargoBin) {
        $env:PATH = "$cargoBin;$env:PATH"
    }

    $localTmp = Join-Path $repoRoot "target\tmp"
    New-Item -ItemType Directory -Force -Path $localTmp | Out-Null
    $env:TMP = $localTmp
    $env:TEMP = $localTmp

    $distDir = Join-Path $repoRoot "dist\windows"
    New-Item -ItemType Directory -Force -Path $distDir | Out-Null

    if (-not $SkipNodeBuild) {
        Write-Host "[BUILD] Building rhm-node (release)..." -ForegroundColor Cyan
        cargo build --release -p rhm-node
        if ($LASTEXITCODE -ne 0) { throw "rhm-node release build failed" }
    }

    $desktopCrate = Join-Path $repoRoot "crates\rhm-desktop\Cargo.toml"
    $hasDesktop = Test-Path $desktopCrate
    if ($hasDesktop) {
        Write-Host "[BUILD] Building rhm-desktop (release)..." -ForegroundColor Cyan
        cargo build --release -p rhm-desktop
        if ($LASTEXITCODE -ne 0) { throw "rhm-desktop release build failed" }
    } else {
        Write-Host "[INFO] crates/rhm-desktop not present; skipping rhm-desktop build." -ForegroundColor DarkGray
    }

    Write-Host "[BUILD] Building rhm-installer (release)..." -ForegroundColor Cyan
    cargo build --release -p rhm-installer
    if ($LASTEXITCODE -ne 0) { throw "rhm-installer release build failed" }

    $releaseDir = Join-Path $repoRoot "target\release"
    $staged = New-Object System.Collections.Generic.List[string]

    foreach ($bin in @("rhm-installer.exe", "rhm-node.exe", "rhm-desktop.exe", "tsfunnel.dll")) {
        $src = Join-Path $releaseDir $bin
        if (Test-Path $src) {
            $dst = Join-Path $distDir $bin
            Copy-Item -Force $src $dst
            $staged.Add($dst)
            Write-Host "[STAGE] Copied $bin -> $dst" -ForegroundColor Green
        }
    }

    # Check go/ directory for prebuilt tsfunnel.dll if not in target/release
    if (-not (Test-Path (Join-Path $distDir "tsfunnel.dll"))) {
        $goDll = Get-ChildItem -Path (Join-Path $repoRoot "go") -Filter "tsfunnel.dll" -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($goDll) {
            $dst = Join-Path $distDir "tsfunnel.dll"
            Copy-Item -Force $goDll.FullName $dst
            $staged.Add($dst)
            Write-Host "[STAGE] Copied tsfunnel.dll from $($goDll.FullName) -> $dst" -ForegroundColor Green
        }
    }

    if (-not $NoZip -and $staged.Count -gt 0) {
        $zipPath = Join-Path $distDir "RemoteHarnessMCP-Windows-Setup.zip"
        if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
        Compress-Archive -Path $staged.ToArray() -DestinationPath $zipPath -CompressionLevel Optimal
        Write-Host "[PACK] Created $zipPath" -ForegroundColor Green
    }

    Write-Host ""
    Write-Host "=== dist/windows/ Artifacts ===" -ForegroundColor Cyan
    Get-ChildItem -Path $distDir | ForEach-Object {
        $hash = (Get-FileHash -Algorithm SHA256 $_.FullName).Hash.Substring(0, 16)
        $kb = [math]::Round($_.Length / 1KB, 1)
        Write-Host ("  {0,-36} {1,8} KB   sha256:{2}..." -f $_.Name, $kb, $hash)
    }
} finally {
    Pop-Location
}
