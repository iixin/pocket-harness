# Screen-off wake-lock test.
#
# Starts a real turn through the local API (no UI tapping), turns the display
# off, waits N minutes, then answers a pending approval through the API and
# verifies the turn finished while the screen stayed off.
param(
  [int]$Minutes = 5,
  [string]$Serial = 'emulator-5554'
)
$ErrorActionPreference = 'Stop'
$adb = Join-Path $env:LOCALAPPDATA 'Android\Sdk\platform-tools\adb.exe'
$root = Split-Path $PSScriptRoot -Parent
$shots = Join-Path $root 'shots'
New-Item -ItemType Directory -Force -Path $shots | Out-Null

$endpoint = (& $adb -s $Serial shell "run-as com.nearby.agent cat files/endpoint.json") | ConvertFrom-Json
& $adb -s $Serial forward --remove-all | Out-Null
& $adb -s $Serial forward tcp:38100 "tcp:$($endpoint.port)" | Out-Null
$headers = @{ Authorization = "Bearer $($endpoint.token)" }
$api = 'http://127.0.0.1:38100'

function Invoke-Api($method, $body) {
  Invoke-RestMethod -Method Post -Uri "$api/api/$method" -Headers $headers `
    -ContentType 'application/json' -Body ($body | ConvertTo-Json -Compress)
}

function Get-State {
  $value = (Invoke-WebRequest -UseBasicParsing -Uri "$api/api/bootstrap" -Headers $headers).Content |
    ConvertFrom-Json | ForEach-Object { $_.value }
  $session = $value.sessions[0]
  [pscustomobject]@{ id = $session.id; running = $session.running; seq = $session.lastSeq }
}

$state = Get-State
# Always start from a fresh session so the model actually reaches for tools.
$created = Invoke-Api 'session.create' @{}
$sid = $created.value.id
Write-Host "session=$sid (new) liveState=$($state.running)/$($state.seq)"

# Make sure the screen is on and the UI is not required for the turn.
& $adb -s $Serial shell input keyevent 26 | Out-Null
Invoke-Api 'session.prompt' @{ sessionId = $sid; text = '构建挂了，直接修好它' } | Out-Null
$deadline = (Get-Date).AddSeconds(20)
do {
  Start-Sleep -Milliseconds 500
  $state = Get-State
} while (-not $state.running -and (Get-Date) -lt $deadline)
Write-Host "started: running=$($state.running) seq=$($state.seq)"

& $adb -s $Serial shell input keyevent 26 | Out-Null
$offAt = Get-Date
Write-Host "screen off at $($offAt.ToString('HH:mm:ss')); waiting $Minutes min..."

$pending = $null
for ($i = 0; $i -lt $Minutes * 2; $i++) {
  Start-Sleep -Seconds 30
  $state = Get-State
  $history = (Invoke-WebRequest -UseBasicParsing `
      -Uri "$api/api/session.history?sessionId=$sid" -Headers $headers).Content |
    ConvertFrom-Json | ForEach-Object { $_.value.frames }
  $request = $history | Where-Object { $_.type -eq 'approval/requested' } | Select-Object -Last 1
  $resolved = $history | Where-Object { $_.type -eq 'approval/resolved' -and $_.data.approvalId -eq $request.data.approvalId }
  if ($request -and -not $resolved) { $pending = $request.data.approvalId }
  Write-Host ("t+{0,3}s running={1} seq={2} pending={3}" -f ($i * 30 + 30), $state.running, $state.seq, $pending)
  if (-not $state.running) { break }
}

& $adb -s $Serial exec-out screencap -p > (Join-Path $shots "screenoff-awake.png")

if ($state.running -and $pending) {
  Write-Host "approving $pending while screen stays off"
  Invoke-Api 'approval.respond' @{ sessionId = $sid; approvalId = $pending; outcome = 'allowed-once' } | Out-Null
  Start-Sleep -Seconds 12
}

$final = Get-State
Write-Host "final: running=$($final.running) seq=$($final.seq)"
& $adb -s $Serial shell "dumpsys power | grep -i nearby"
& $adb -s $Serial exec-out screencap -p > (Join-Path $shots "screenoff-final.png")
& $adb -s $Serial shell input keyevent 26 | Out-Null
