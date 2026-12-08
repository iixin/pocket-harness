# Packs <repo>/packages/mobile-bridge into the APK's distribution payload.
#
#   .\scripts\build-dist.ps1
#   .\scripts\build-dist.ps1 -BundleDir <repo>\packages\mobile-bridge
#
# Output (all inside apps/android/app/build/generated/apk/dist, a Gradle build
# output that is never committed; build.gradle adds build/generated/apk as an
# extra asset root, so it lands at assets/dist/** in the APK):
#   bundle.tgz       npm-pack-layout tarball (package/…)
#   manifest.json    name, version, sha256, size, DSH range, pairing method
#   install.md       human guide; the phone fills {{BASE_URL}} per request
#   BUILD.json       extraction stamp / build record
#
# The manifest records the exact sha256 and size of the tarball shipped next to
# it, so a client can verify the download without trusting the transfer.

param(
  [string]$BundleDir = (Join-Path (Split-Path (Split-Path (Split-Path $PSScriptRoot -Parent) -Parent) -Parent) 'packages\mobile-bridge'),
  [string]$OutDir = (Join-Path (Split-Path $PSScriptRoot -Parent) 'app\build\generated\apk\dist'),
  [long]$SourceDateEpoch = 1577836800,   # 2020-01-01T00:00:00Z
  [switch]$SkipClientBuild,
  [switch]$WhatIf
)

$ErrorActionPreference = 'Stop'
$BundleDir = (Resolve-Path $BundleDir).Path
$packageJsonPath = Join-Path $BundleDir 'package.json'
if (-not (Test-Path $packageJsonPath)) { throw "bundle package.json missing: $packageJsonPath" }
$templatePath = Join-Path $BundleDir 'dist\install.md.tpl'
if (-not (Test-Path $templatePath)) { throw "install template missing: $templatePath" }
$package = Get-Content $packageJsonPath -Raw | ConvertFrom-Json
$version = [string]$package.version
$name = [string]$package.name
$dshRange = [string]$package.engines.dsh

if ($WhatIf) {
  foreach ($pair in @(
      @('bundle dir', $BundleDir, $true),
      @('package.json', $packageJsonPath, $true),
      @('install template', $templatePath, $true),
      @('output dir', $OutDir, $false))) {
    $exists = Test-Path -LiteralPath $pair[1]
    Write-Host ("[whatif] {0,-18} {1} {2}" -f $pair[0], $(if ($exists) { 'OK     ' } elseif ($pair[2]) { 'MISSING' } else { 'will create' }), $pair[1])
    if (-not $exists -and $pair[2]) { throw "build-dist path self-check failed: $($pair[1])" }
  }
  Write-Host "[whatif] build-dist: monorepo paths OK ($name@$version, out=$OutDir)"
  return
}

Write-Host "pack: $name@$version from $BundleDir"

# The client half (device sidebar panel, composer buttons, ?session= deep link)
# exists only as generated `lib/client.js`. Regenerate it here, unconditionally:
# packing the prebuilt file is exactly how an APK ends up shipping an older panel
# than the source tree. `-SkipClientBuild` exists only for offline packaging.
$mergeScript = Join-Path $BundleDir 'scripts\merge-client.mjs'
$clientBundle = Join-Path $BundleDir 'lib\client.js'
if ($SkipClientBuild) {
  if (-not (Test-Path $clientBundle)) { throw "lib/client.js missing and -SkipClientBuild given: $clientBundle" }
  Write-Warning "client bundle NOT regenerated (-SkipClientBuild): shipping existing lib/client.js"
} elseif (Test-Path $mergeScript) {
  $node = (Get-Command node -ErrorAction SilentlyContinue | Select-Object -First 1).Source
  if (-not $node) { throw "node not found on PATH: cannot rebuild lib/client.js from src/client (pass -SkipClientBuild only if you really mean to ship the prebuilt bundle)" }
  Push-Location $BundleDir
  try {
    & $node 'scripts/merge-client.mjs'
    if ($LASTEXITCODE -ne 0) { throw "merge-client.mjs failed with exit code $LASTEXITCODE" }
  } finally {
    Pop-Location
  }
  Write-Host "client bundle regenerated from src/client"
} else {
  if (-not (Test-Path $clientBundle)) { throw "neither scripts/merge-client.mjs nor lib/client.js found in $BundleDir" }
  Write-Warning "scripts/merge-client.mjs missing: shipping existing lib/client.js as-is"
}

$staging = Join-Path ([IO.Path]::GetTempPath()) ("dsh-mobile-bridge-pack-" + [Guid]::NewGuid().ToString('N'))
$packageRoot = Join-Path $staging 'package'
New-Item -ItemType Directory -Force $packageRoot | Out-Null

function Copy-BundleEntry([string]$entry) {
  $source = Join-Path $BundleDir $entry
  if (-not (Test-Path $source)) { return }
  $target = Join-Path $packageRoot $entry
  $parent = Split-Path $target -Parent
  if ($parent) { New-Item -ItemType Directory -Force $parent | Out-Null }
  if ((Get-Item $source).PSIsContainer) {
    Copy-Item $source $target -Recurse -Force
  } else {
    Copy-Item $source $target -Force
  }
}

# Everything the runtime needs; tests/scripts stay out of the shipped tarball.
foreach ($entry in @('package.json', 'cordis.patch.yml', 'lib', 'locale', 'docs', 'icon.svg', 'README.md')) {
  Copy-BundleEntry $entry
}

# Deterministic tar: one fixed mtime for every staged file *and* directory.
# Copy-Item preserves file mtimes but directories get the pack time, and tar
# records both, so without this the same source yields a new sha every run.
$fixed = [DateTimeOffset]::FromUnixTimeSeconds($SourceDateEpoch).UtcDateTime
Get-ChildItem $staging -Recurse -Force | ForEach-Object {
  $_.LastWriteTimeUtc = $fixed
  $_.LastAccessTimeUtc = $fixed
  $_.CreationTimeUtc = $fixed
}
(Get-Item $staging).LastWriteTimeUtc = $fixed
(Get-Item $staging).LastAccessTimeUtc = $fixed
(Get-Item $staging).CreationTimeUtc = $fixed

$tarball = Join-Path $staging 'bundle.tgz'
$tar = Join-Path $env:SystemRoot 'System32\tar.exe'
if (-not (Test-Path $tar)) { $tar = 'tar' }
& $tar -czf $tarball -C $staging package
if ($LASTEXITCODE -ne 0) { throw "tar failed with exit code $LASTEXITCODE" }

# tar's gzip filter stamps the wall clock into the gzip header (bytes 4..7), so
# two packs of identical content taken a second apart still hash differently.
# Zero that field: a zero mtime means "no timestamp", the archive stays valid.
$tgzBytes = [IO.File]::ReadAllBytes($tarball)
if ($tgzBytes.Length -lt 18 -or $tgzBytes[0] -ne 0x1f -or $tgzBytes[1] -ne 0x8b -or $tgzBytes[2] -ne 0x08) {
  throw "bundle.tgz is not gzip: header check failed"
}
$tgzBytes[4] = 0; $tgzBytes[5] = 0; $tgzBytes[6] = 0; $tgzBytes[7] = 0
[IO.File]::WriteAllBytes($tarball, $tgzBytes)

$sha256 = (Get-FileHash $tarball -Algorithm SHA256).Hash.ToLowerInvariant()
$size = (Get-Item $tarball).Length
if ($size -le 0) { throw 'bundle.tgz is empty' }
$builtAt = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')

if (Test-Path $OutDir) { Remove-Item $OutDir -Recurse -Force }
New-Item -ItemType Directory -Force $OutDir | Out-Null
Copy-Item $tarball (Join-Path $OutDir 'bundle.tgz') -Force

$manifest = [ordered]@{
  schema = 1
  generatedAt = $builtAt
  bundle = [ordered]@{
    name = $name
    version = $version
    file = 'bundle.tgz'
    sha256 = $sha256
    size = $size
    mime = 'application/gzip'
  }
  dsh = [ordered]@{
    engines = $dshRange
    manifestVersion = 1
  }
  pairing = [ordered]@{
    scheme = 'bearer'
    header = 'Authorization: Bearer <pairing code>'
    codeSource = 'phone Settings -> 本机 Host -> 6-digit pairing code'
    endpoints = [ordered]@{
      manifest = '/dist/manifest.json'
      install = '/dist/install.md'
      bundle = '/dist/bundle.tgz'
    }
  }
  install = [ordered]@{
    command = "dsh plugin --profile <profile> add ./$name-$version.tgz"
    verify = 'sha256'
  }
}
[IO.File]::WriteAllText((Join-Path $OutDir 'manifest.json'), ($manifest | ConvertTo-Json -Depth 8), [Text.UTF8Encoding]::new($false))

# Render the per-bundle values now; {{BASE_URL}} is filled in by the phone per
# request, so the served guide always names the address the client used.
$install = [IO.File]::ReadAllText($templatePath)
$install = $install.Replace('{{BUNDLE_NAME}}', $name)
$install = $install.Replace('{{BUNDLE_VERSION}}', $version)
$install = $install.Replace('{{BUNDLE_FILE}}', "$name-$version.tgz")
$install = $install.Replace('{{BUNDLE_SHA256}}', $sha256)
$install = $install.Replace('{{BUNDLE_SIZE}}', [string]$size)
$install = $install.Replace('{{DSH_RANGE}}', $dshRange)
[IO.File]::WriteAllText((Join-Path $OutDir 'install.md'), $install, [Text.UTF8Encoding]::new($false))

$build = [ordered]@{
  rev = $sha256                     # full bundle sha256: the extraction stamp identity
  revShort = $sha256.Substring(0, 12)
  builtAt = $builtAt
  bundle = "$name@$version"
  sha256 = $sha256
  size = $size
  dsh = $dshRange
  sourceDateEpoch = $SourceDateEpoch
  clientBundle = 'lib/client.js (regenerated from src/client by scripts/merge-client.mjs)'
}
[IO.File]::WriteAllText((Join-Path $OutDir 'BUILD.json'), ($build | ConvertTo-Json -Depth 5), [Text.UTF8Encoding]::new($false))

Remove-Item $staging -Recurse -Force -ErrorAction SilentlyContinue

Write-Host ("bundle.tgz  {0:N1} KB  sha256={1}" -f ($size / 1KB), $sha256)
Write-Host "dist assets -> $OutDir"
