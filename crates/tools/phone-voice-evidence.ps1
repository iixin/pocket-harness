# Real-device acceptance for voice input in the official UI.
#
#   .\tools\phone-voice-evidence.ps1 [-Serial 3B15AJ01UBZ00000] [-Wav <16k mono wav>]
#
# 1. clears logcat,
# 2. clicks the voice-stream microphone in the official UI (WebView CDP),
# 3. plays a Chinese speech WAV **out of this PC's speakers** the moment the
#    plugin starts listening (an automated run has no human to speak; the phone
#    speaker itself cannot be used because the plugin's echo cancellation is
#    doing its job — see tools/phone-mic-probe.mjs),
# 4. screenshots the phone while listening and after the text lands,
# 5. saves the Host's `[voice]` logcat lines.
#
# Evidence lands in artifacts/voice/.
param(
  [string]$Serial = '3B15AJ01UBZ00000',
  [string]$Wav = $env:VOICE_WAV,
  [string]$Cdp = 'http://127.0.0.1:9223'
)
$ErrorActionPreference = 'Stop'
if (-not $Wav) { throw 'pass -Wav <16k mono wav> (or set VOICE_WAV)' }
if (-not (Test-Path -LiteralPath $Wav)) { throw "wav not found: $Wav" }
$root = Split-Path $PSScriptRoot -Parent
$out = Join-Path $root 'artifacts\voice'
New-Item -ItemType Directory -Force $out | Out-Null

$adb = Join-Path $env:LOCALAPPDATA 'Android\Sdk\platform-tools\adb.exe'
if (-not (Test-Path $adb)) { $adb = 'adb' }

# The WebView devtools socket is named after the app's current pid.
$pidText = (& $adb -s $Serial shell pidof com.nearby.agent).Trim()
if (-not $pidText) { throw 'com.nearby.agent is not running' }
$appPid = ($pidText -split '\s+')[0]
& $adb -s $Serial forward --remove tcp:9223 2>&1 | Out-Null
& $adb -s $Serial forward tcp:9223 "localabstract:webview_devtools_remote_$appPid" | Out-Null
Write-Host "app pid=$appPid cdp=$Cdp"

& $adb -s $Serial logcat -c | Out-Null
$log = Join-Path $out '40-ui-evidence.log'
Remove-Item $log -ErrorAction SilentlyContinue

$job = Start-Job -ScriptBlock {
  param($root, $log, $Cdp, $Wav)
  Set-Location $root
  node tools/phone-voice-ui.mjs --cdp $Cdp --timeout 40 2>&1 | Tee-Object -FilePath $log
} -ArgumentList $root, $log, $Cdp, $Wav

$deadline = (Get-Date).AddSeconds(40)
$listeningSeen = $false
$played = $false
while ((Get-Date) -lt $deadline) {
  if (Test-Path $log) {
    $text = Get-Content $log -Raw -Encoding UTF8 -ErrorAction SilentlyContinue
    if (-not $listeningSeen -and $text -match 'listening') {
      $listeningSeen = $true
      Write-Host 'listening: playing the speech WAV on the PC speakers'
      (New-Object System.Media.SoundPlayer $Wav).PlaySync()
      Start-Sleep -Milliseconds 600
      & $adb -s $Serial exec-out screencap -p > (Join-Path $out '41-listening.png')
      $played = $true
    }
    if ($text -match 'PASS:|FAIL:') { break }
  }
  Start-Sleep -Milliseconds 150
}
Wait-Job $job -Timeout 60 | Out-Null
$result = Receive-Job $job | Out-String
Remove-Job $job -Force
Write-Host $result

Start-Sleep -Milliseconds 800
& $adb -s $Serial exec-out screencap -p > (Join-Path $out '42-transcript.png')

$voiceLog = Join-Path $out '43-voice-logcat.log'
& $adb -s $Serial logcat -d -s rhost:V |
  Select-String -Pattern '\[voice\]|voice-stream asr key' |
  ForEach-Object { $_.Line } | Set-Content -Encoding UTF8 $voiceLog
Get-Content $voiceLog

if (-not $played) { throw 'the plugin never reached the listening phase' }
if ($result -notmatch 'PASS:') { throw 'no transcript reached the composer' }
Write-Host "evidence: $out"
