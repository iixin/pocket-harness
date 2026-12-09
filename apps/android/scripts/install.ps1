# Installs the debug APK on a connected device and launches it.
param(
  [string]$Serial = ''
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$adb = Join-Path $env:LOCALAPPDATA 'Android\Sdk\platform-tools\adb.exe'
$apk = Join-Path $root 'app\build\outputs\apk\debug\app-debug.apk'
if (-not (Test-Path $apk)) { throw "APK missing at $apk; run scripts/build-apk.ps1 first" }

$target = @()
if ($Serial) { $target = @('-s', $Serial) }

& $adb @target install -r $apk
if ($LASTEXITCODE -ne 0) { throw "adb install failed" }

& $adb @target shell am start -n com.nearby.agent/.MainActivity
if ($LASTEXITCODE -ne 0) { throw "adb am start failed" }

& $adb @target shell "ps -A | grep nearby" 
