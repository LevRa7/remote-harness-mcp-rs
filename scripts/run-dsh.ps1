param(
    [Parameter(Mandatory = $true)]
    [string]$Task,
    [ValidateSet("low", "high", "max")]
    [string]$Reasoning = "high",
    [string]$WorkDir = "D:\MyProjects\remote-harness-mcp-rs",
    [string]$RefDir = "D:\MyProjects\Antigravity-mash"
)

$ErrorActionPreference = "Stop"

# Load OPENCODE_API_KEY from local opencode auth.json without printing it
$authPath = Join-Path $env:USERPROFILE ".local\share\opencode\auth.json"
if (-not $env:OPENCODE_API_KEY -and (Test-Path $authPath)) {
    $auth = Get-Content $authPath -Raw | ConvertFrom-Json
    $entry = $auth.'opencode-go'
    if ($entry) {
        if ($entry.key) { $env:OPENCODE_API_KEY = [string]$entry.key }
        elseif ($entry.apiKey) { $env:OPENCODE_API_KEY = [string]$entry.apiKey }
        elseif ($entry.token) { $env:OPENCODE_API_KEY = [string]$entry.token }
    }
}
if (-not $env:OPENCODE_API_KEY) {
    throw "OPENCODE_API_KEY is not set and could not be loaded from $authPath"
}

$env:ELECTRON_RUN_AS_NODE = "1"
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
$localTmp = Join-Path $WorkDir "target\tmp"
New-Item -ItemType Directory -Force -Path $localTmp | Out-Null
$env:TMP = $localTmp
$env:TEMP = $localTmp

$exe = "D:\Programs\DeepSeek Harness\DeepSeek Harness.exe"
$cli = "D:\Programs\DeepSeek Harness\resources\app.asar\dsh\node_modules\@deepseek-ai\dsh\lib\bin.js"

$runId = [guid]::NewGuid().ToString("N")
$patchFile = Join-Path $WorkDir ".dsh-patch-$runId.yml"
$stdoutFile = Join-Path $env:TEMP "dsh-out-$runId.log"
$stderrFile = Join-Path $env:TEMP "dsh-err-$runId.log"
$taskFile = Join-Path $env:TEMP "dsh-task-$runId.txt"

$patchYaml = @"
- id: llm-pi-ai
  config:
    providers:
      opencode-go: {}
- id: agent-default-model
  config:
    provider: opencode-go
    model: deepseek-v4.1-flash
    reasoningEffort: $Reasoning
"@
$utf8NoBom = New-Object System.Text.UTF8Encoding $false
[System.IO.File]::WriteAllText($patchFile, $patchYaml, $utf8NoBom)
[System.IO.File]::WriteAllText($taskFile, $Task, $utf8NoBom)

try {
    $argsList = @(
        "`"$cli`"",
        "--profile", "headless",
        "--patch", "`"$patchFile`"",
        "--permission-mode", "workspace-write",
        "--approval-policy", "never",
        "--add-dir", "`"$RefDir`"",
        "-"
    )
    $proc = Start-Process -FilePath $exe `
        -ArgumentList $argsList `
        -WorkingDirectory $WorkDir `
        -NoNewWindow -Wait -PassThru `
        -RedirectStandardInput $taskFile `
        -RedirectStandardOutput $stdoutFile `
        -RedirectStandardError $stderrFile

    if (Test-Path $stdoutFile) {
        $out = Get-Content $stdoutFile -Raw -Encoding UTF8 -ErrorAction SilentlyContinue
        if ($out) { Write-Output $out }
    }
    if (Test-Path $stderrFile) {
        $err = Get-Content $stderrFile -Raw -Encoding UTF8 -ErrorAction SilentlyContinue
        if ($err) { [Console]::Error.WriteLine($err) }
    }
    exit $proc.ExitCode
} finally {
    Remove-Item $patchFile, $stdoutFile, $stderrFile, $taskFile -Force -ErrorAction SilentlyContinue
}
