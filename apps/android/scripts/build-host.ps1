# Builds the in-process Rust Host (`libdsh_host_android.so`, from the
# <repo>/crates workspace) for the requested Android ABIs and copies it into the
# APK's jniLibs next to libagentd.so.
#
#   .\scripts\build-host.ps1                 # connected device ABI (auto)
#   .\scripts\build-host.ps1 -Abi arm64      # phone only
#   .\scripts\build-host.ps1 -Abi arm64,x86_64
#   .\scripts\build-host.ps1 -Abi both       # both (release)
#   .\scripts\build-host.ps1 -WhatIf         # path/syntax self-check only
param(
  [string[]]$Abi = @('auto'),
  [ValidateSet('release', 'dev')][string]$Profile = 'release',
  [switch]$WhatIf
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent                              # apps/android
$repoRoot = Split-Path (Split-Path $root -Parent) -Parent             # repo root
$source = Join-Path $repoRoot 'crates'
$out = Join-Path $root 'app\src\main\jniLibs'
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$registry = Join-Path $cargoHome 'registry'

if ($WhatIf) {
  foreach ($pair in @(
      @('rust workspace', $source, $true),
      @('android-jni crate', (Join-Path $source 'crates\android-jni\Cargo.toml'), $true),
      @('jniLibs output', $out, $false),
      @('cargo registry (optional)', $registry, $false))) {
    $exists = Test-Path -LiteralPath $pair[1]
    Write-Host ("[whatif] {0,-24} {1} {2}" -f $pair[0], $(if ($exists) { 'OK     ' } elseif ($pair[2]) { 'MISSING' } else { 'optional/will create' }), $pair[1])
    if (-not $exists -and $pair[2]) { throw "build-host path self-check failed: $($pair[1])" }
  }
  Write-Host '[whatif] build-host: monorepo paths OK (no container, no cargo)'
  return
}

$adb = Join-Path $env:LOCALAPPDATA 'Android\Sdk\platform-tools\adb.exe'
if (-not (Test-Path $adb)) { $adb = 'adb' }

# Normalize the ABI list: allow `-Abi arm64,x86_64`, `-Abi both`, `-Abi auto`.
$tokens = @($Abi | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim().ToLowerInvariant() } | Where-Object { $_ })
if ($tokens -contains 'both') { $tokens += @('arm64', 'x86_64') }
if ($tokens.Count -eq 0 -or $tokens -contains 'auto') {
  $detected = 'x86_64'
  try {
    $devices = & $adb devices | Select-String "`tdevice$" | ForEach-Object { $_.Line.Split("`t")[0] }
    $serial = $env:ANDROID_SERIAL
    if ($serial -and ($devices -contains $serial)) {
      $detected = if ($serial -like 'emulator-*') { 'x86_64' } else { 'arm64' }
    } elseif ($devices.Count -eq 1) {
      $detected = if ($devices[0] -like 'emulator-*') { 'x86_64' } else { 'arm64' }
    } elseif ($devices.Count -gt 1) {
      $physical = $devices | Where-Object { $_ -notlike 'emulator-*' } | Select-Object -First 1
      $detected = if ($physical) { 'arm64' } else { 'x86_64' }
    }
  } catch {}
  $tokens = @($detected)
}

$targets = @()
foreach ($token in $tokens) {
  switch ($token) {
    'arm64' { if ($targets -notcontains 'arm64-v8a') { $targets += 'arm64-v8a' } }
    'arm64-v8a' { if ($targets -notcontains 'arm64-v8a') { $targets += 'arm64-v8a' } }
    'x86_64' { if ($targets -notcontains 'x86_64') { $targets += 'x86_64' } }
    default { throw "unknown ABI: $token (use auto|arm64|x86_64|both)" }
  }
}
if ($targets.Count -eq 0) { throw 'no ABI selected' }
Write-Host "host abis: $($targets -join ',') (profile $Profile)"

$started = Get-Date
$staging = Join-Path $source 'artifacts\android-jniLibs'
$ndkTargets = ($targets | ForEach-Object { "-t $_" }) -join ' '
$profileArg = if ($Profile -eq 'dev') { '--profile dev' } else { '--release' }
$registryArgs = @()
if (Test-Path -LiteralPath $registry) { $registryArgs = @('-v', "${registry}:/usr/local/cargo/registry") }
# Same downgraded-session wrapper as the other build scripts: bare `wslc run`
# would land in the empty admin session and pull the image forever.
& (Join-Path $PSScriptRoot 'wslc-run.ps1') `
  -TimeoutSec 1800 `
  -Label dsh-host-build `
  -RequireImage 'rust-android-builder:latest' `
  -WslcArgs (@(
    'run', '--rm',
    '-v', "${source}:/work",
    '-w', '/work'
  ) + $registryArgs + @(
    'rust-android-builder:latest',
    'sh', '-c', "cargo ndk $ndkTargets -o /work/artifacts/android-jniLibs build $profileArg -p dsh-android-jni"
  ))
if ($LASTEXITCODE -ne 0) { throw "cargo ndk (dsh-android-jni) failed with exit code $LASTEXITCODE" }

foreach ($target in $targets) {
  $built = Join-Path $staging "$target\libdsh_host_android.so"
  if (-not (Test-Path $built)) { throw "missing $built" }
  $destination = Join-Path $out "$target"
  New-Item -ItemType Directory -Force $destination | Out-Null
  Copy-Item $built (Join-Path $destination 'libdsh_host_android.so') -Force
  $size = (Get-Item $built).Length / 1MB
  Write-Host ("{0,-12} libdsh_host_android.so {1:N1} MB" -f $target, $size)
}
Write-Host ("dsh host .so built in {0:N1}s" -f ((Get-Date) - $started).TotalSeconds)
