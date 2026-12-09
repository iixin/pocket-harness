# Builds both Rust Android libraries the APK ships:
#
#   1. `libagentd.so`         — legacy mesh runtime (`agentd`), source:
#                               apps/android/agentd (its own cargo workspace;
#                               owns the EasyTier mesh :17873 + pairing store)
#   2. `libdsh_host_android.so` — in-process DSH Host (`dsh-android-jni`),
#                               source: <repo>/crates, built by build-host.ps1
#
# Both land in apps/android/app/src/main/jniLibs/<abi>/ and are packaged by
# `gradle :app:assembleDebug`. build-apk.ps1 calls this script for the .so step.
# The two components are independent workspaces: `agentd` is the imported legacy
# mesh runtime, `crates` is the monorepo kernel/host workspace.
#
# -Abi auto         : follow connected device(s); with several devices prefer the phone
# -Abi arm64        : the phone ABI
# -Abi x86_64       : the emulator ABI
# -Abi both         : both
# -Abi arm64,x86_64 : explicit list (any order; `-Abi arm64 -Abi x86_64` also works)
# -Profile dev      : incremental, no LTO, no debuginfo (local loop)
# -SkipAgentd       : only the DSH Host (no mesh runtime; the app then has no :17873)
# -SkipHost         : only agentd
# -WhatIf           : resolve and print every path, then exit before any container build
param(
  [string[]]$Abi = @('auto'),
  [ValidateSet('release', 'dev')][string]$Profile = 'release',
  [switch]$SkipAgentd,
  [switch]$SkipHost,
  [switch]$WhatIf
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent                              # apps/android
$repoRoot = Split-Path (Split-Path $root -Parent) -Parent             # repo root
$crates = Join-Path $repoRoot 'crates'
$agentdDir = Join-Path $root 'agentd'
$agentdCargo = Join-Path $agentdDir 'Cargo.toml'
$androidJni = Join-Path $crates 'crates\android-jni\Cargo.toml'
$out = Join-Path $root 'app\src\main\jniLibs'
$hostScript = Join-Path $PSScriptRoot 'build-host.ps1'

# Cargo registry to reuse: the shared workspace cache is what the legacy repo
# used, so mounting it keeps offline/repeat builds fast. Never required.
$registryCandidates = @()
if ($env:CARGO_HOME) { $registryCandidates += (Join-Path $env:CARGO_HOME 'registry') }
$registryCandidates += (Join-Path (Split-Path $repoRoot -Parent) '.cargo-registry')
$registryCandidates += (Join-Path $env:USERPROFILE '.cargo\registry')
$registry = $registryCandidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1

if ($WhatIf) {
  $checks = @(
    @('rust workspace (host)', $crates, (-not $SkipHost)),
    @('dsh-android-jni', $androidJni, (-not $SkipHost)),
    @('agentd crate', $agentdCargo, (-not $SkipAgentd)),
    @('agentd sources', (Join-Path $agentdDir 'src'), (-not $SkipAgentd)),
    @('jniLibs output', $out, $false),
    @('build-host.ps1', $hostScript, (-not $SkipHost)))
  foreach ($pair in $checks) {
    $exists = Test-Path -LiteralPath $pair[1]
    Write-Host ("[whatif] {0,-22} {1} {2}" -f $pair[0], $(if ($exists) { 'OK     ' } elseif ($pair[2]) { 'MISSING' } else { 'will create' }), $pair[1])
    if (-not $exists -and $pair[2]) { throw "build-rust path self-check failed: $($pair[1])" }
  }
  Write-Host ("[whatif] cargo registry: {0}" -f $(if ($registry) { $registry } else { '(none found; container default)' }))
  Write-Host '[whatif] build-rust: monorepo paths OK (no container, no cargo)'
  return
}

if (-not $SkipAgentd -and -not (Test-Path -LiteralPath $agentdCargo)) {
  throw "agentd crate missing at $agentdCargo (expected the imported legacy mesh runtime)"
}
if (-not $SkipHost -and -not (Test-Path -LiteralPath $androidJni)) {
  throw "dsh-android-jni crate missing at $androidJni"
}
if (-not (Test-Path -LiteralPath $out)) { New-Item -ItemType Directory -Force $out | Out-Null }

$adb = Join-Path $env:LOCALAPPDATA 'Android\Sdk\platform-tools\adb.exe'
if (-not (Test-Path $adb)) { $adb = 'adb' }

# Normalize the ABI list: allow `-Abi arm64,x86_64`, `-Abi both`, `-Abi auto`.
$tokens = @($Abi | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim().ToLowerInvariant() } | Where-Object { $_ })
if ($tokens -contains 'both') { $tokens += @('arm64', 'x86_64') }
if ($tokens.Count -eq 0 -or $tokens -contains 'auto') {
  $detected = 'arm64'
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
  Write-Host "target abi: $detected (set -Abi both or -Abi arm64,x86_64 to package several)"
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

# Drop stale ABIs so Gradle never packages a library we did not build.
foreach ($abiDir in @('arm64-v8a', 'x86_64')) {
  if ($targets -notcontains $abiDir) {
    Remove-Item (Join-Path $out $abiDir) -Recurse -Force -ErrorAction SilentlyContinue
  }
}

$ndkTargets = ($targets | ForEach-Object { "-t $_" }) -join ' '
$profileArg = if ($Profile -eq 'dev') { '--profile dev' } else { '--release' }
$registryArgs = @()
if ($registry) { $registryArgs = @('-v', "${registry}:/usr/local/cargo/registry") }

if (-not $SkipAgentd) {
  Write-Host "agentd abis: $($targets -join ',') (profile $Profile, crate $agentdDir)"
  $started = Get-Date
  # Same downgraded-session wrapper as the other build scripts: a bare
  # `wslc run` lands in the empty admin session and pulls the image forever.
  & (Join-Path $PSScriptRoot 'wslc-run.ps1') `
    -TimeoutSec 1800 `
    -Label agentd-build `
    -RequireImage 'rust-android-builder:latest' `
    -WslcArgs (@(
      'run', '--rm',
      '-v', "${repoRoot}:/work",
      '-w', '/work/apps/android/agentd'
    ) + $registryArgs + @(
      'rust-android-builder:latest',
      'sh', '-c', "cargo ndk $ndkTargets -o /work/apps/android/app/src/main/jniLibs build $profileArg"
    ))
  if ($LASTEXITCODE -ne 0) { throw "cargo ndk (agentd) failed with exit code $LASTEXITCODE" }
  foreach ($target in $targets) {
    $built = Join-Path $out "$target\libagentd.so"
    if (-not (Test-Path $built)) { throw "missing $built" }
    Write-Host ("{0,-12} libagentd.so {1:N1} MB" -f $target, ((Get-Item $built).Length / 1MB))
  }
  Write-Host ("agentd .so built in {0:N1}s" -f ((Get-Date) - $started).TotalSeconds)
}

if (-not $SkipHost) {
  # The in-process DSH Host owns its own cargo-ndk call and jniLibs copy.
  & $hostScript -Abi $Abi -Profile $Profile
  if ($LASTEXITCODE -ne 0) { throw "build-host.ps1 failed with exit code $LASTEXITCODE" }
}

Write-Host "jniLibs:"
Get-ChildItem $out -Recurse -File -Filter *.so | ForEach-Object {
  Write-Host ("  {0}  {1:N1} MB" -f $_.FullName.Substring($out.Length + 1), ($_.Length / 1MB))
}
