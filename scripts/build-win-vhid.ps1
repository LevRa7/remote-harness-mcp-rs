<#
.SYNOPSIS
    Builds, catalogs, and optionally test-signs the rhm-vhid UMDF2 + VHF driver.
.DESCRIPTION
    Requires Visual Studio 2022 Build Tools + Windows Driver Kit (WDK).
    Stages rhm-vhid.dll, rhm-vhid.inf, and rhm-vhid.cat into
    drivers/rhm-vhid/dist/<Arch>/ so build-win-installer.ps1 can bundle them.
#>
param(
    [ValidateSet("x64", "arm64")]
    [string]$Arch = "x64",
    [switch]$TestSign,
    [string]$CertSubject = "CN=RemoteHarnessMCP Test Driver"
)

$ErrorActionPreference = "Stop"
$repoRoot = Split-Path -Parent $PSScriptRoot
$drvSrc = Join-Path $repoRoot "drivers\rhm-vhid"
$outDir = Join-Path $drvSrc "dist\$Arch"
New-Item -ItemType Directory -Force -Path $outDir | Out-Null

# Locate Windows Kits WDK headers/libs
$kitsRoot = "${env:ProgramFiles(x86)}\Windows Kits\10"
if (-not (Test-Path $kitsRoot)) {
    throw "Windows Kits 10 / WDK not found at '$kitsRoot'. Install WDK 10/11 first."
}

$latestVer = Get-ChildItem (Join-Path $kitsRoot "Include") -Directory |
    Where-Object { Test-Path (Join-Path $_.FullName "um\vhf.h") } |
    Sort-Object Name -Descending |
    Select-Object -First 1

if (-not $latestVer) {
    throw "WDK UMDF2/VHF header (um\vhf.h) not found under '$kitsRoot\Include'. Ensure WDK is installed."
}

$ver = $latestVer.Name
$wdfInc = Join-Path $kitsRoot "Include\wdf\umdf\2.15"
if (-not (Test-Path $wdfInc)) {
    $wdfInc = (Get-ChildItem (Join-Path $kitsRoot "Include\wdf\umdf") -Directory | Sort-Object Name -Descending | Select-Object -First 1).FullName
}

$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
if (-not (Test-Path $vswhere)) {
    throw "vswhere.exe not found; Visual Studio 2022 Build Tools are required."
}
$vsPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $vsPath) {
    throw "Visual Studio C++ toolchain not found."
}

$vcvars = if ($Arch -eq "arm64") {
    Join-Path $vsPath "VC\Auxiliary\Build\vcvarsamd64_arm64.bat"
} else {
    Join-Path $vsPath "VC\Auxiliary\Build\vcvars64.bat"
}

$dllOut = Join-Path $outDir "rhm-vhid.dll"
$objOut = Join-Path $outDir "driver.obj"
$wdfLib = Join-Path $kitsRoot "Lib\wdf\umdf\$Arch\2.15"
$umLib = Join-Path $kitsRoot "Lib\$ver\um\$Arch"
$vhfLib = Join-Path $umLib "vhfum.lib"

$compileCmd = @(
    "`"$vcvars`"",
    "&& cl.exe /nologo /LD /O2 /W4 /DUMDF_USING_NTSTATUS /D_UNICODE /DUNICODE",
    "/I`"$drvSrc`" /I`"$wdfInc`" /I`"$kitsRoot\Include\$ver\um`" /I`"$kitsRoot\Include\$ver\shared`"",
    "/Fo`"$objOut`" `"$drvSrc\driver.c`"",
    "/link /DLL /OUT:`"$dllOut`" /LIBPATH:`"$wdfLib`" /LIBPATH:`"$umLib`" `"$vhfLib`" WdfDriverStubUm.lib ntdll.lib"
) -join " "

Write-Host "[WDK] Compiling rhm-vhid.dll ($Arch, SDK $ver)..." -ForegroundColor Cyan
cmd.exe /c $compileCmd
if ($LASTEXITCODE -ne 0) { throw "rhm-vhid compilation failed" }
Remove-Item -Force $objOut -ErrorAction SilentlyContinue

Copy-Item -Force (Join-Path $drvSrc "rhm-vhid.inf") (Join-Path $outDir "rhm-vhid.inf")

$inf2cat = Join-Path $kitsRoot "bin\$ver\x86\inf2cat.exe"
if (-not (Test-Path $inf2cat)) {
    $inf2cat = Join-Path $kitsRoot "bin\x86\inf2cat.exe"
}
if (Test-Path $inf2cat) {
    $osTarget = if ($Arch -eq "arm64") { "10_VB_ARM64" } else { "10_VB_X64" }
    Write-Host "[WDK] Generating rhm-vhid.cat ($osTarget)..." -ForegroundColor Cyan
    & $inf2cat /driver:"$outDir" /os:$osTarget
    if ($LASTEXITCODE -ne 0) { throw "Inf2Cat failed" }
}

if ($TestSign) {
    $signtool = Join-Path $kitsRoot "bin\$ver\x64\signtool.exe"
    if (-not (Test-Path $signtool)) { throw "signtool.exe not found at $signtool" }

    $cert = Get-ChildItem Cert:\CurrentUser\My | Where-Object { $_.Subject -eq $CertSubject } | Select-Object -First 1
    if (-not $cert) {
        Write-Host "[SIGN] Creating self-signed test certificate '$CertSubject'..." -ForegroundColor Yellow
        $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $CertSubject -CertStoreLocation Cert:\CurrentUser\My
    }
    foreach ($f in @("rhm-vhid.dll", "rhm-vhid.cat")) {
        $p = Join-Path $outDir $f
        if (Test-Path $p) {
            & $signtool sign /fd SHA256 /s My /sha1 $cert.Thumbprint $p
            if ($LASTEXITCODE -ne 0) { throw "signtool failed for $p" }
        }
    }
}

Write-Host "[OK] Staged rhm-vhid driver package in $outDir" -ForegroundColor Green
