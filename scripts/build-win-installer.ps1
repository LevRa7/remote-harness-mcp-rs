<#
.SYNOPSIS
    Builds and packages the Remote Harness MCP Windows GUI Installer bundle.
.DESCRIPTION
    Builds rhm-node, rhm-desktop (if present in crates/), and rhm-installer in release mode,
    stages the resulting binaries (plus tsfunnel.dll if built) into dist/windows/ (or
    dist/windows/<ArchLabel>/ when -Target or -ArchLabel is specified), and produces a
    distributable ZIP archive with SHA256 checksums.
#>
param(
    [string]$Target = "",
    [ValidateSet("", "x64", "x86", "arm64")]
    [string]$ArchLabel = "",
    [switch]$NoTsnet,
    [switch]$SkipNodeBuild,
    [switch]$BuildStandaloneNode,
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

    $isArchScoped = (-not [string]::IsNullOrWhiteSpace($Target)) -or (-not [string]::IsNullOrWhiteSpace($ArchLabel))

    if ([string]::IsNullOrWhiteSpace($ArchLabel)) {
        switch ($Target) {
            "i686-pc-windows-msvc"    { $ArchLabel = "x86" }
            "aarch64-pc-windows-msvc" { $ArchLabel = "arm64" }
            default                   { $ArchLabel = "x64" }
        }
    }

    $UpdaterArch = switch ($ArchLabel) {
        "x64"   { "x86_64" }
        "x86"   { "x86" }
        "arm64" { "aarch64" }
        default { throw "Unsupported ArchLabel '$ArchLabel'" }
    }

    $localTmp = Join-Path $repoRoot "target\tmp"
    New-Item -ItemType Directory -Force -Path $localTmp | Out-Null
    $env:TMP = $localTmp
    $env:TEMP = $localTmp

    $distDir = if ($isArchScoped) {
        Join-Path $repoRoot "dist\windows\$ArchLabel"
    } else {
        Join-Path $repoRoot "dist\windows"
    }
    New-Item -ItemType Directory -Force -Path $distDir | Out-Null

    $stageDir = if ($isArchScoped) {
        $dir = Join-Path $localTmp "stage-$ArchLabel"
        if (Test-Path $dir) { Remove-Item -Recurse -Force $dir }
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $dir
    } else {
        $distDir
    }

    $targetArgs = @()
    if (-not [string]::IsNullOrWhiteSpace($Target)) {
        $targetArgs = @("--target", $Target)
    }

    $featureArgs = @()
    if ($NoTsnet) {
        $featureArgs = @("--no-default-features")
    }

    if ($BuildStandaloneNode -and -not $SkipNodeBuild) {
        Write-Host "[BUILD] Building standalone rhm-node (release, arch=$ArchLabel, tsnet=$(-not $NoTsnet))..." -ForegroundColor Cyan
        & cargo build --release -p rhm-node @targetArgs @featureArgs
        if ($LASTEXITCODE -ne 0) { throw "rhm-node release build failed" }
    }

    $desktopCrate = Join-Path $repoRoot "crates\rhm-desktop\Cargo.toml"
    $hasDesktop = Test-Path $desktopCrate
    if ($hasDesktop) {
        Write-Host "[BUILD] Building multi-call rhm-desktop (release, arch=$ArchLabel, tsnet=$(-not $NoTsnet))..." -ForegroundColor Cyan
        & cargo build --release -p rhm-desktop @targetArgs @featureArgs
        if ($LASTEXITCODE -ne 0) { throw "rhm-desktop release build failed" }
    } else {
        Write-Host "[INFO] crates/rhm-desktop not present; skipping rhm-desktop build." -ForegroundColor DarkGray
    }

    $brokerCrate = Join-Path $repoRoot "crates\rhm-input-broker\Cargo.toml"
    if (Test-Path $brokerCrate) {
        Write-Host "[BUILD] Building rhm-input-broker (release, arch=$ArchLabel)..." -ForegroundColor Cyan
        & cargo build --release -p rhm-input-broker @targetArgs
        if ($LASTEXITCODE -ne 0) { throw "rhm-input-broker release build failed" }
    }

    $releaseDir = if (-not [string]::IsNullOrWhiteSpace($Target)) {
        Join-Path $repoRoot "target\$Target\release"
    } else {
        Join-Path $repoRoot "target\release"
    }

    # Pack multi-call rhm-desktop.exe and rhm-input-broker.exe into a compressed payload ZIP
    # embedded directly inside rhm-installer.exe. tsfunnel.dll is published separately for on-demand download.
    $payloadFiles = New-Object System.Collections.Generic.List[string]
    foreach ($pbin in @("rhm-desktop.exe", "rhm-input-broker.exe")) {
        $psrc = Join-Path $releaseDir $pbin
        if (Test-Path $psrc) {
            $payloadFiles.Add($psrc)
        }
    }

    $payloadZip = Join-Path $localTmp "rhm-payload-$ArchLabel.zip"
    if (Test-Path $payloadZip) { Remove-Item -Force $payloadZip }
    $driverDistDir = Join-Path $repoRoot "drivers\rhm-vhid\dist\$ArchLabel"
    if (Test-Path (Join-Path $driverDistDir "rhm-vhid.inf")) {
        $driverStage = Join-Path $localTmp "driver-stage-$ArchLabel\driver"
        if (Test-Path $driverStage) { Remove-Item -Recurse -Force $driverStage }
        New-Item -ItemType Directory -Force -Path $driverStage | Out-Null
        Copy-Item -Force (Join-Path $driverDistDir "*") $driverStage
        $payloadFiles.Add($driverStage)
        Write-Host "[PACK] Including staged rhm-vhid driver bundle from $driverDistDir" -ForegroundColor Cyan
    }
    if ($payloadFiles.Count -gt 0) {
        Write-Host "[PACK] Embedding $($payloadFiles.Count) payload file(s) into $payloadZip..." -ForegroundColor Cyan
        Compress-Archive -Path $payloadFiles.ToArray() -DestinationPath $payloadZip -CompressionLevel Optimal
        $env:RHM_EMBED_PAYLOAD_ZIP = $payloadZip
    }

    Write-Host "[BUILD] Building self-contained rhm-installer (release, arch=$ArchLabel)..." -ForegroundColor Cyan
    try {
        & cargo build --release -p rhm-installer @targetArgs
        if ($LASTEXITCODE -ne 0) { throw "rhm-installer release build failed" }
    } finally {
        Remove-Item Env:RHM_EMBED_PAYLOAD_ZIP -ErrorAction SilentlyContinue
    }

    $staged = New-Object System.Collections.Generic.List[string]
    $portableFiles = New-Object System.Collections.Generic.List[string]
    $bins = @("rhm-installer.exe", "rhm-desktop.exe", "rhm-input-broker.exe")

    foreach ($bin in $bins) {
        $src = Join-Path $releaseDir $bin
        if (Test-Path $src) {
            $dst = Join-Path $stageDir $bin
            Copy-Item -Force $src $dst
            # Ensure staged binaries do not inherit a Low Mandatory Integrity Level
            # (e.g. when built inside a sandboxed folder), which would otherwise
            # cause Windows to launch rhm-installer.exe at Low Integrity (os error 5).
            try { & icacls $dst /setintegritylevel Medium 2>&1 | Out-Null } catch {}
            $staged.Add($dst)
            if ($bin -ne "rhm-installer.exe") {
                $portableFiles.Add($dst)
            }
            Write-Host "[STAGE] Copied $bin -> $dst" -ForegroundColor Green
        }
    }

    # Add CLI shims into the portable ZIP so `rhm` and `rhm-node` work out of the box
    if (Test-Path (Join-Path $stageDir "rhm-desktop.exe")) {
        $shimBody = "@echo off`r`n`"%~dp0rhm-desktop.exe`" --cli %*`r`n"
        foreach ($shimName in @("rhm.cmd", "rhm-node.cmd")) {
            $shimPath = Join-Path $stageDir $shimName
            Set-Content -Path $shimPath -Value $shimBody -Encoding ASCII -NoNewline
            $portableFiles.Add($shimPath)
        }
    }

    # Build stripped standalone tsfunnel DLL for on-demand GitHub Releases download (not embedded in installer/ZIP)
    $tsfunnelAssetName = "tsfunnel-windows-$UpdaterArch.dll"
    $tsfunnelOutPath = Join-Path $distDir $tsfunnelAssetName
    if (-not $NoTsnet) {
        $goCmd = Get-Command go -ErrorAction SilentlyContinue
        if ($goCmd) {
            $goArch = switch ($ArchLabel) {
                "x64"   { "amd64" }
                "x86"   { "386" }
                "arm64" { "arm64" }
                default { "amd64" }
            }
            $prevGoos = $env:GOOS
            $prevGoarch = $env:GOARCH
            $prevCgo = $env:CGO_ENABLED
            $prevCc = $env:CC
            $prevPath = $env:PATH
            try {
                $env:GOOS = "windows"
                $env:GOARCH = $goArch
                $env:CGO_ENABLED = "1"
                if (-not [string]::IsNullOrWhiteSpace($env:RHM_MSYS_BIN) -and (Test-Path $env:RHM_MSYS_BIN)) {
                    $env:PATH = "$($env:RHM_MSYS_BIN);$prevPath"
                }
                if (-not [string]::IsNullOrWhiteSpace($env:RHM_GO_CC)) {
                    $env:CC = $env:RHM_GO_CC
                }
                Write-Host "[BUILD] Building standalone stripped $tsfunnelAssetName (GOARCH=$goArch)..." -ForegroundColor Cyan
                Push-Location (Join-Path $repoRoot "go")
                try {
                    & go build -buildmode=c-shared -trimpath -ldflags="-s -w" -o $tsfunnelOutPath ts_funnel.go
                    if ($LASTEXITCODE -ne 0) { throw "Failed to build $tsfunnelAssetName" }
                } finally {
                    Pop-Location
                }
                $headerOut = [System.IO.Path]::ChangeExtension($tsfunnelOutPath, ".h")
                if (Test-Path $headerOut) { Remove-Item -Force $headerOut }
                try { & icacls $tsfunnelOutPath /setintegritylevel Medium 2>&1 | Out-Null } catch {}
                Write-Host "[STAGE] Created $tsfunnelOutPath" -ForegroundColor Green
            } finally {
                $env:GOOS = $prevGoos
                $env:GOARCH = $prevGoarch
                $env:CGO_ENABLED = $prevCgo
                $env:CC = $prevCc
                $env:PATH = $prevPath
            }
        } else {
            Write-Host "[WARN] Go compiler not found; skipping standalone $tsfunnelAssetName build." -ForegroundColor Yellow
        }
    }

    if ($isArchScoped) {
        # Ensure no loose un-arch-scoped binaries remain in dist/windows/<ArchLabel>/
        foreach ($stale in @("rhm-installer.exe", "rhm-node.exe", "rhm-desktop.exe", "tsfunnel.dll")) {
            $stalePath = Join-Path $distDir $stale
            if (Test-Path $stalePath) {
                Remove-Item -Force $stalePath
            }
        }

        $installerSrc = Join-Path $stageDir "rhm-installer.exe"
        if (-not (Test-Path $installerSrc)) {
            throw "Expected staged installer at $installerSrc"
        }
        $namedInstaller = Join-Path $distDir "rhm-installer-windows-$ArchLabel.exe"
        Copy-Item -Force $installerSrc $namedInstaller
        try { & icacls $namedInstaller /setintegritylevel Medium 2>&1 | Out-Null } catch {}
        Write-Host "[STAGE] Created $namedInstaller" -ForegroundColor Green

        # Publish multi-call rhm-desktop.exe under both desktop and legacy node asset names for self-updaters
        $desktopSrc = Join-Path $stageDir "rhm-desktop.exe"
        if (Test-Path $desktopSrc) {
            foreach ($destName in @("rhm-desktop-windows-$UpdaterArch.exe", "rhm-node-windows-$UpdaterArch.exe")) {
                $namedBin = Join-Path $distDir $destName
                Copy-Item -Force $desktopSrc $namedBin
                try { & icacls $namedBin /setintegritylevel Medium 2>&1 | Out-Null } catch {}
                Write-Host "[STAGE] Created $namedBin" -ForegroundColor Green
            }
        }
    }

    $zipName = if ($isArchScoped) {
        "RemoteHarnessMCP-Windows-$ArchLabel.zip"
    } else {
        "RemoteHarnessMCP-Windows-Setup.zip"
    }

    if (-not $NoZip -and $portableFiles.Count -gt 0) {
        $zipPath = Join-Path $distDir $zipName
        if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
        Compress-Archive -Path $portableFiles.ToArray() -DestinationPath $zipPath -CompressionLevel Optimal
        Write-Host "[PACK] Created portable $zipPath ($($portableFiles.Count) files, no duplicate installer)" -ForegroundColor Green
    }

    if ($isArchScoped) {
        $checksumName = "SHA256SUMS-windows-$ArchLabel.txt"
        $checksumPath = Join-Path $distDir $checksumName
        $checksumTargets = @(
            "rhm-installer-windows-$ArchLabel.exe",
            "rhm-node-windows-$UpdaterArch.exe",
            "rhm-desktop-windows-$UpdaterArch.exe",
            $tsfunnelAssetName,
            $zipName
        )
        $lines = New-Object System.Collections.Generic.List[string]
        foreach ($name in $checksumTargets) {
            $itemPath = Join-Path $distDir $name
            if (Test-Path $itemPath) {
                $fullHash = (Get-FileHash -Algorithm SHA256 $itemPath).Hash.ToLowerInvariant()
                $lines.Add("$fullHash  $name")
            }
        }
        Set-Content -Path $checksumPath -Value $lines -Encoding ASCII
        Write-Host "[HASH] Created $checksumPath" -ForegroundColor Green
    }

    Write-Host ""
    Write-Host "=== $distDir Artifacts ===" -ForegroundColor Cyan
    Get-ChildItem -Path $distDir -File | ForEach-Object {
        $hash = (Get-FileHash -Algorithm SHA256 $_.FullName).Hash.Substring(0, 16)
        $kb = [math]::Round($_.Length / 1KB, 1)
        Write-Host ("  {0,-40} {1,8} KB   sha256:{2}..." -f $_.Name, $kb, $hash)
    }
} finally {
    Pop-Location
}
