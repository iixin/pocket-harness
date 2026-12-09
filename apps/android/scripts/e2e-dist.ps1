# End-to-end check of the phone-as-distributor path, on the emulator.
#
#   .\scripts\e2e-dist.ps1 -Serial emulator-5554
#
# It proves, without printing the pairing code:
#   1. GET /dist/manifest.json and /dist/install.md are public;
#   2. GET /dist/bundle.tgz is 401 without the pairing code;
#   3. the same request with the phone's code downloads a bundle whose size and
#      sha256 match the manifest;
#   4. `dsh plugin --profile <temp> add <tgz>` installs and enables the bundle,
#      and `dsh --profile <temp> --dump-config` shows its composed row.
#
# The temp profile is removed unless -KeepProfile is passed.

param(
  [string]$Serial = 'emulator-5554',
  [string]$TempProfile = 'disttest-e2e',
  [switch]$KeepProfile
)

$ErrorActionPreference = 'Stop'
$adb = Join-Path $env:LOCALAPPDATA 'Android\Sdk\platform-tools\adb.exe'
if (-not (Test-Path $adb)) { $adb = 'adb' }
$port = 17875
$base = "http://127.0.0.1:$port"
$work = Join-Path $env:TEMP ("dsh-dist-e2e-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force $work | Out-Null
$tgz = Join-Path $work 'dsh-mobile-bridge.tgz'

function Fail([string]$message) {
  Write-Host "FAIL: $message"
  exit 1
}

try {
  & $adb -s $Serial forward "tcp:$port" "tcp:$port" | Out-Null
  if ($LASTEXITCODE -ne 0) { Fail "adb forward failed" }

  $manifestResponse = Invoke-WebRequest -Uri "$base/dist/manifest.json" -UseBasicParsing -TimeoutSec 10
  $manifest = $manifestResponse.Content | ConvertFrom-Json
  Write-Host "manifest 200: $($manifest.bundle.name)@$($manifest.bundle.version) size=$($manifest.bundle.size) sha=$($manifest.bundle.sha256.Substring(0,12))... dsh=$($manifest.dsh.engines)"
  if ($manifest.bundle.name -ne 'dsh-mobile-bridge') { Fail "unexpected bundle name" }

  $installResponse = Invoke-WebRequest -Uri "$base/dist/install.md" -UseBasicParsing -TimeoutSec 10
  $installText = [string]$installResponse.Content
  Write-Host "install.md 200: $($installText.Length) chars"
  foreach ($marker in 'dsh plugin --profile', '/dist/bundle.tgz', 'Authorization: Bearer') {
    if (-not $installText.Contains($marker)) { Fail "install.md is missing $marker" }
  }
  if (-not $installText.Contains($manifest.bundle.sha256)) { Fail "install.md does not carry the manifest sha256" }

  $denied = $false
  try {
    Invoke-WebRequest -Uri "$base/dist/bundle.tgz" -UseBasicParsing -TimeoutSec 10 | Out-Null
  } catch {
    $denied = [int]$_.Exception.Response.StatusCode -eq 401
  }
  if (-not $denied) { Fail "bundle.tgz must be 401 without the pairing code" }
  Write-Host "bundle without token: 401 (manifest + install.md stay public)"

  $code = (& $adb -s $Serial shell run-as com.nearby.agent cat files/rhost/pair-code.txt).Trim()
  if ($code -notmatch '^\d{6}$') { Fail "cannot read the phone pairing code" }

  & curl.exe -fsS -H "Authorization: Bearer $code" -o $tgz "$base/dist/bundle.tgz"
  if ($LASTEXITCODE -ne 0) { Fail "curl failed with $LASTEXITCODE" }
  $size = (Get-Item $tgz).Length
  $sha = (Get-FileHash $tgz -Algorithm SHA256).Hash.ToLowerInvariant()
  if ($size -ne [int64]$manifest.bundle.size) { Fail "size $size != manifest $($manifest.bundle.size)" }
  if ($sha -ne $manifest.bundle.sha256) { Fail "sha256 $sha != manifest $($manifest.bundle.sha256)" }
  Write-Host "bundle with token: 200 size=$size sha match"

  if (Test-Path (Join-Path $env:USERPROFILE ".dsh\profiles\$TempProfile")) {
    Remove-Item (Join-Path $env:USERPROFILE ".dsh\profiles\$TempProfile") -Recurse -Force
  }
  & dsh plugin --profile $TempProfile add $tgz | Out-Host
  if ($LASTEXITCODE -ne 0) { Fail "dsh plugin add failed" }

  $dump = (& dsh --profile $TempProfile --dump-config) -join "`n"
  if ($LASTEXITCODE -ne 0) { Fail "dsh --dump-config failed" }
  foreach ($marker in '# == dsh-mobile-bridge', '- id: mobile-bridge', 'listenPort: 17872', 'listenPort: 17874') {
    if (-not $dump.Contains($marker)) { Fail "composed profile is missing $marker" }
  }
  Write-Host "dsh plugin add: installed + bundle enabled; dump-config shows the mobile-bridge row"
  Write-Host 'PASS'
}
finally {
  Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
  if (-not $KeepProfile) {
    Remove-Item (Join-Path $env:USERPROFILE ".dsh\profiles\$TempProfile") -Recurse -Force -ErrorAction SilentlyContinue
  }
}
