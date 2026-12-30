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

    if (-not $SkipNodeBuild) {
        Write-Host "[BUILD] Building rhm-node (release, arch=$ArchLabel, tsnet=$(-not $NoTsnet))..." -ForegroundColor Cyan
        & cargo build --release -p rhm-node @targetArgs @featureArgs
        if ($LASTEXITCODE -ne 0) { throw "rhm-node release build failed" }
    }

    $desktopCrate = Join-Path $repoRoot "crates\rhm-desktop\Cargo.toml"
    $hasDesktop = Test-Path $desktopCrate
    if ($hasDesktop) {
        Write-Host "[BUILD] Building rhm-desktop (release, arch=$ArchLabel, tsnet=$(-not $NoTsnet))..." -ForegroundColor Cyan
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

    # Pack rhm-node.exe, rhm-desktop.exe, rhm-input-broker.exe, and tsfunnel.dll into a compressed payload ZIP
    # embedded directly inside rhm-installer.exe so the installer is a single self-contained .exe.
    $payloadFiles = New-Object System.Collections.Generic.List[string]
    foreach ($pbin in @("rhm-node.exe", "rhm-desktop.exe", "rhm-input-broker.exe")) {
        $psrc = Join-Path $releaseDir $pbin
        if (Test-Path $psrc) {
            $payloadFiles.Add($psrc)
        }
    }
    $tsfunnelPath = $null
    if (-not $NoTsnet) {
        $directDll = Join-Path $releaseDir "tsfunnel.dll"
        if (Test-Path $directDll) {
            $tsfunnelPath = $directDll
        } else {
            $buildDll = Get-ChildItem -Path (Join-Path $releaseDir "build") -Filter "tsfunnel.dll" -Recurse -ErrorAction SilentlyContinue |
                Sort-Object LastWriteTime -Descending | Select-Object -First 1
            if ($buildDll) {
                $tsfunnelPath = $buildDll.FullName
            } elseif (-not $isArchScoped) {
                $goDllEarly = Get-ChildItem -Path (Join-Path $repoRoot "go") -Filter "tsfunnel.dll" -Recurse -ErrorAction SilentlyContinue |
                    Sort-Object LastWriteTime -Descending | Select-Object -First 1
                if ($goDllEarly) {
                    $tsfunnelPath = $goDllEarly.FullName
                }
            }
        }
        if ($tsfunnelPath) {
            $payloadFiles.Add($tsfunnelPath)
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
    $bins = @("rhm-installer.exe", "rhm-node.exe", "rhm-desktop.exe", "rhm-input-broker.exe")
    if (-not $NoTsnet) {
        $bins += "tsfunnel.dll"
    }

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
            Write-Host "[STAGE] Copied $bin -> $dst" -ForegroundColor Green
        }
    }

    # Check go/ directory for prebuilt tsfunnel.dll only for default local x64 builds with tsnet enabled
    if (-not $NoTsnet -and -not $isArchScoped -and -not (Test-Path (Join-Path $stageDir "tsfunnel.dll"))) {
        $goDll = Get-ChildItem -Path (Join-Path $repoRoot "go") -Filter "tsfunnel.dll" -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($goDll) {
            $dst = Join-Path $stageDir "tsfunnel.dll"
            Copy-Item -Force $goDll.FullName $dst
            try { & icacls $dst /setintegritylevel Medium 2>&1 | Out-Null } catch {}
            $staged.Add($dst)
            Write-Host "[STAGE] Copied tsfunnel.dll from $($goDll.FullName) -> $dst" -ForegroundColor Green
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

        foreach ($pair in @(
            @{ Source = "rhm-node.exe";    Dest = "rhm-node-windows-$UpdaterArch.exe" },
            @{ Source = "rhm-desktop.exe"; Dest = "rhm-desktop-windows-$UpdaterArch.exe" }
        )) {
            $binSrc = Join-Path $stageDir $pair.Source
            if (Test-Path $binSrc) {
                $namedBin = Join-Path $distDir $pair.Dest
                Copy-Item -Force $binSrc $namedBin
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

    if (-not $NoZip -and $staged.Count -gt 0) {
        $zipPath = Join-Path $distDir $zipName
        if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
        Compress-Archive -Path $staged.ToArray() -DestinationPath $zipPath -CompressionLevel Optimal
        Write-Host "[PACK] Created $zipPath" -ForegroundColor Green
    }

    if ($isArchScoped) {
        $checksumName = "SHA256SUMS-windows-$ArchLabel.txt"
        $checksumPath = Join-Path $distDir $checksumName
        $checksumTargets = @(
            "rhm-installer-windows-$ArchLabel.exe",
            "rhm-node-windows-$UpdaterArch.exe",
            "rhm-desktop-windows-$UpdaterArch.exe",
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
