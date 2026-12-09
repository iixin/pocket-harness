# Runs `wslc --session <wslc-cli-$env:USERNAME> <args>` with the privileges of the
# normal user (the current process runs at High Mandatory Level and cannot start
# containers in that session), with output redirected to a file and a hard
# timeout. Override the session with WSL_CLI_SESSION.
#
# Why runas: `wslc --session ... run ...` from an elevated process
# returns E_ACCESSDENIED. `runas /trustlevel:0x20000` drops to a normal-user
# token, which is the only working path on this host.
#
# Never call bare `wslc run` without --session: it falls back to the empty
# admin session and tries to pull the image from the network forever.
param(
  [int]$TimeoutSec = 900,
  [string]$Label = 'run',
  [string]$RequireImage = '',
  [Parameter(ValueFromRemainingArguments = $true)][string[]]$WslcArgs
)
$ErrorActionPreference = 'Stop'

# Session name is derived at runtime, never baked in: the per-user session that
# owns the local images is `wslc-cli-<username>`.
$session = if ($env:WSL_CLI_SESSION) {
  $env:WSL_CLI_SESSION
} elseif ($env:USERNAME) {
  "wslc-cli-$env:USERNAME"
} else {
  'wslc-cli-dsh'
}

if ($WslcArgs.Count -gt 0 -and $WslcArgs[0] -eq '--') {
  $WslcArgs = $WslcArgs[1..($WslcArgs.Count - 1)]
}
if ($WslcArgs.Count -eq 0) {
  throw 'wslc-run: no arguments given'
}

$root = Split-Path $PSScriptRoot -Parent
$logDir = Join-Path $root '.wslc'
New-Item -ItemType Directory -Force $logDir | Out-Null
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$safeLabel = ($Label -replace '[^A-Za-z0-9._-]', '-')
$log = Join-Path $logDir "$safeLabel-$stamp.log"
$bat = Join-Path $logDir "$safeLabel-$stamp.cmd"

$wslc = 'C:\Program Files\WSL\wslc.exe'
if (-not (Test-Path $wslc)) { throw "wslc not found at $wslc" }

# Preflight: never let `wslc run` discover a missing image and pull it from the
# network (that path hangs forever on this host). Read-only `images` works from
# the elevated shell, so this check is cheap and safe.
if ($RequireImage) {
  $imageName = ($RequireImage -split ':')[0]
  $images = & $wslc --session $session images 2>&1
  if ($LASTEXITCODE -ne 0) {
    throw "wslc preflight: cannot list images in $session (exit $LASTEXITCODE). Refusing to run."
  }
  $hit = $images | Where-Object { $_ -match ('^\s*' + [regex]::Escape($imageName) + '\s') }
  if (-not $hit) {
    throw "wslc preflight: image '$RequireImage' is missing from $session. Build it locally; do NOT pull from the network."
  }
  Write-Host "wslc preflight: $RequireImage present"
}

function Quote-Arg([string]$value) {
  if ($value -match '^[A-Za-z0-9_./:=+@%{},-]+$') { return $value }
  return '"' + $value + '"'
}

$quoted = ($WslcArgs | ForEach-Object { Quote-Arg $_ }) -join ' '
$lines = @(
  '@echo off',
  "`"$wslc`" --session $session $quoted > `"$log`" 2>&1",
  "echo __WSLCRUN_EXIT__=%ERRORLEVEL% >> `"$log`""
)
Set-Content -Path $bat -Value $lines -Encoding ASCII

Write-Host "wslc-run: $Label (timeout ${TimeoutSec}s)"
Write-Host "  log: $log"

# runas opens a detached console; we can only observe the redirect file.
# Invoke runas.exe directly (not via Start-Process: that path exits silently
# without ever launching the batch on this host).
$runas = Join-Path $env:WINDIR 'System32\runas.exe'
$inner = if ($bat -match '\s') { 'cmd /c ""' + $bat + '""' } else { 'cmd /c ' + $bat }
& $runas /trustlevel:0x20000 $inner | Out-Null

$deadline = (Get-Date).AddSeconds($TimeoutSec)
$exitCode = $null
while ((Get-Date) -lt $deadline) {
  Start-Sleep -Milliseconds 500
  if (Test-Path $log) {
    $tail = Get-Content -LiteralPath $log -Tail 3 -ErrorAction SilentlyContinue
    foreach ($line in $tail) {
      if ($line -match '__WSLCRUN_EXIT__=(\d+)') { $exitCode = [int]$Matches[1] }
    }
    if ($null -ne $exitCode) { break }
  }
}

if ($null -eq $exitCode) {
  Write-Host "wslc-run: TIMEOUT after ${TimeoutSec}s; killing the redirected command"
  Get-CimInstance Win32_Process -ErrorAction SilentlyContinue |
    Where-Object { $_.CommandLine -and $_.CommandLine.Contains($bat) } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
  if (Test-Path $log) { Get-Content -LiteralPath $log -Tail 40 }
  exit 124
}

# Surface the tail of the output; the full log stays on disk.
if (Test-Path $log) {
  $content = Get-Content -LiteralPath $log -ErrorAction SilentlyContinue
  $content = $content | Where-Object { $_ -notmatch '^__WSLCRUN_EXIT__=' }
  if ($content.Count -gt 250) {
    Write-Host "wslc-run: showing last 250 of $($content.Count) lines ($log)"
    $content = $content | Select-Object -Last 250
  }
  $content | ForEach-Object { Write-Host $_ }
}
exit $exitCode
