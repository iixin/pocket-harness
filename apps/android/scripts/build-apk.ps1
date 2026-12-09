# Full APK build: generated assets -> Rust .so -> Gradle assembleDebug.
#
# Layout: this script lives in `apps/android/scripts`, so `$root` is the Gradle
# app root (`apps/android`) and the Rust workspace is `<repo>/crates`.
# Nothing official is committed: the DSH Web shell is extracted from the local
# desktop install's app.asar, and the phone's distribution payload is packed from
# packages\mobile-bridge. Both land under apps/android/app/build/generated/ and
# are merged as extra asset roots by apps/android/app/build.gradle.
#
# Default is the fast local loop: dev cargo profile (incremental, no LTO) and
# only the connected device ABI.
#   .\scripts\build-apk.ps1                      # fast, phone/emulator ABI
#   .\scripts\build-apk.ps1 -Release             # release profile (shipping)
#   .\scripts\build-apk.ps1 -Abi arm64,x86_64    # both ABIs, one APK
#   .\scripts\build-apk.ps1 -Abi both            # implies -Release
#   .\scripts\build-apk.ps1 -AsarPath C:\...\app.asar   # non-default DSH install
#   .\scripts\build-apk.ps1 -WhatIf              # path/syntax self-check only
param(
  [string[]]$Abi = @('auto'),
  [switch]$Release,
  [string]$AsarPath,
  [switch]$WhatIf
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent                              # apps/android
$repoRoot = Split-Path (Split-Path $root -Parent) -Parent             # repo root
$crates = Join-Path $repoRoot 'crates'

# Reading back what Gradle actually packed needs zip access (an APK is a zip).
if (-not ('System.IO.Compression.ZipFile' -as [type])) {
  Add-Type -AssemblyName System.IO.Compression.FileSystem
}

function Get-ApkAssetSha256([string]$ApkPath, [string]$EntryName) {
  $zip = [IO.Compression.ZipFile]::OpenRead($ApkPath)
  try {
    $entry = $zip.GetEntry($EntryName)
    if (-not $entry) { throw "APK entry missing: $EntryName" }
    $stream = $entry.Open()
    try {
      $sha = [Security.Cryptography.SHA256]::Create()
      try { $hash = $sha.ComputeHash($stream) } finally { $sha.Dispose() }
      return (($hash | ForEach-Object { $_.ToString('x2') }) -join '')
    } finally {
      $stream.Dispose()
    }
  } finally {
    $zip.Dispose()
  }
}

function Get-ApkAssetText([string]$ApkPath, [string]$EntryName) {
  $zip = [IO.Compression.ZipFile]::OpenRead($ApkPath)
  try {
    $entry = $zip.GetEntry($EntryName)
    if (-not $entry) { return $null }
    $stream = $entry.Open()
    try {
      $reader = New-Object IO.StreamReader($stream, ([Text.UTF8Encoding]::new($false)))
      try { return $reader.ReadToEnd() } finally { $reader.Dispose() }
    } finally {
      $stream.Dispose()
    }
  } finally {
    $zip.Dispose()
  }
}

$plan = [ordered]@{
  'app root'                = $root
  'rust workspace'          = $crates
  'mobile-bridge package'   = (Join-Path $repoRoot 'packages\mobile-bridge')
  'official-shell extract'  = (Join-Path $PSScriptRoot 'extract-official-dist.ps1')
  'distribution packer'     = (Join-Path $PSScriptRoot 'build-dist.ps1')
  'rust android build'      = (Join-Path $PSScriptRoot 'build-rust.ps1')
  'gradle project'          = (Join-Path $root 'app\build.gradle')
}
if ($WhatIf) {
  $bad = @()
  foreach ($key in $plan.Keys) {
    $value = $plan[$key]
    if (Test-Path -LiteralPath $value) {
      Write-Host ("[whatif] {0,-22} {1}" -f $key, $value)
    } else {
      Write-Host ("[whatif] {0,-22} MISSING {1}" -f $key, $value)
      $bad += $value
    }
  }
  if ($bad.Count -gt 0) { throw "build-apk path self-check failed: $($bad -join ', ')" }
  Write-Host '[whatif] build-apk: monorepo paths OK (no container, no Gradle)'
  return
}

$abiTokens = @($Abi | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim().ToLowerInvariant() } | Where-Object { $_ })
if ($abiTokens -contains 'both') { $Release = $true }
$profile = if ($Release) { 'release' } else { 'dev' }

$total = [Diagnostics.Stopwatch]::StartNew()
$stage = [Diagnostics.Stopwatch]::StartNew()

# Remote execution is plain SSH; nothing is bundled for the host anymore.
Remove-Item (Join-Path $root 'app\src\main\assets\bin') -Recurse -Force -ErrorAction SilentlyContinue
$stage.Restart()

# Generated assets come first: a missing DSH install must fail in seconds with an
# actionable message instead of after a long Rust + Gradle build.
$extract = Join-Path $PSScriptRoot 'extract-official-dist.ps1'
$defaultAsar = if ($env:LOCALAPPDATA) {
  Join-Path $env:LOCALAPPDATA 'Programs\DeepSeek Harness\resources\app.asar'
} else { '<LOCALAPPDATA>\Programs\DeepSeek Harness\resources\app.asar' }
$probe = if ($AsarPath) { $AsarPath } else { $defaultAsar }
try {
  if ($AsarPath) {
    & $extract -AsarPath $AsarPath
  } else {
    & $extract
  }
} catch {
  throw ("官方 UI 抽取失败: {0}`n未找到本机 DSH 安装（{1}），请用 -AsarPath 指定 app.asar。" -f
    $_.Exception.Message, $probe)
}
Write-Host ("[stage] extract official shell {0:N1}s" -f $stage.Elapsed.TotalSeconds)
$stage.Restart()

# Phone-as-distributor: pack packages\mobile-bridge into a bundle.tgz +
# manifest.json payload, so a fresh computer can pull it from
# GET /dist/bundle.tgz without any network access.
& (Join-Path $PSScriptRoot 'build-dist.ps1')
if ($LASTEXITCODE -ne 0) { throw 'distribution payload build failed' }
# build-dist always re-packs from the current source (regenerating lib/client.js)
# and is deterministic, so this sha identifies *this* build's payload; the
# packaged APK is checked against it below.
$distDir = Join-Path $root 'app\build\generated\apk\dist'
$packedSha = [string](Get-Content (Join-Path $distDir 'BUILD.json') -Raw | ConvertFrom-Json).sha256
if (-not $packedSha -or $packedSha.Length -ne 64) { throw "build-dist did not record a sha256 in $distDir\BUILD.json" }
Write-Host "packed bundle sha256=$packedSha"
Write-Host ("[stage] distribution payload {0:N1}s" -f $stage.Elapsed.TotalSeconds)
$stage.Restart()

& (Join-Path $PSScriptRoot 'build-rust.ps1') -Abi $Abi -Profile $profile
if ($LASTEXITCODE -ne 0) { throw 'rust build failed' }
Write-Host ("[stage] rust android (.so) {0:N1}s" -f $stage.Elapsed.TotalSeconds)
$stage.Restart()

# `build-rust.ps1` drives both Rust Android cdylibs: the in-tree `dsh-android-jni`
# (`libdsh_host_android.so`, source <repo>/crates) and the imported legacy mesh
# runtime `agentd` (`libagentd.so`, source apps/android/agentd).

# Gradle's incremental packaging reopens the previous APK; a half-written one
# from an interrupted build fails with `Could not find EOCD`, and a stale one
# hides whether this build really regenerated its assets.
$apk = Join-Path $root 'app\build\outputs\apk\debug\app-debug.apk'
Remove-Item $apk -Force -ErrorAction SilentlyContinue

# Same downgrade + session pinning as the Rust build: bare `wslc run` would
# land in the empty admin session and pull the image forever.
& (Join-Path $PSScriptRoot 'wslc-run.ps1') `
  -TimeoutSec 1800 `
  -Label gradle `
  -RequireImage 'rust-android-builder:latest' `
  -- run --rm `
  -v "${root}:/work" `
  -w /work `
  -v "${root}\.gradle:/root/.gradle" `
  -v "${root}\.android:/root/.android" `
  rust-android-builder:latest `
  gradle :app:assembleDebug --configuration-cache
if ($LASTEXITCODE -ne 0) { throw "gradle failed with exit code $LASTEXITCODE" }
Write-Host ("[stage] gradle {0:N1}s" -f $stage.Elapsed.TotalSeconds)

if (-not (Test-Path $apk)) { throw "APK missing at $apk" }

# Post-build guard: what shipped inside the APK must be what this run packed and
# what the extraction stamp declares. A stale asset merge fails the build here
# instead of silently serving an older plugin from the phone.
$apkSha = Get-ApkAssetSha256 $apk 'assets/dist/bundle.tgz'
$apkManifest = Get-ApkAssetText $apk 'assets/dist/manifest.json'
$manifestSha = if ($apkManifest) { [string](($apkManifest | ConvertFrom-Json).bundle.sha256) } else { '' }
if ($apkSha -ne $packedSha) {
  throw ("APK payload mismatch: assets/dist/bundle.tgz sha256={0}, packed this run={1}; the APK does not carry current source" -f $apkSha, $packedSha)
}
if ($manifestSha -and ($manifestSha -ne $apkSha)) {
  throw ("APK manifest mismatch: assets/dist/manifest.json declares {0}, assets/dist/bundle.tgz is {1}" -f $manifestSha, $apkSha)
}
Write-Host "verified: APK assets/dist/bundle.tgz sha256=$apkSha == packed sha256"

Write-Host ("APK: {0}  {1:N1} MB  ({2}, total {3:N1}s)" -f `
  $apk, ((Get-Item $apk).Length / 1MB), $profile, $total.Elapsed.TotalSeconds)
