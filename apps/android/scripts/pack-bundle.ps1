# Kept as the historical name for the distributor payload packer; the real work
# now lives in build-dist.ps1, which writes the generated asset tree
# (apps/android/app/build/generated/apk/dist) that app/build.gradle merges.
#
#   .\scripts\pack-bundle.ps1
#   .\scripts\build-dist.ps1            # same thing, current name
param(
  [string]$BundleDir,
  [string]$OutDir
)

$ErrorActionPreference = 'Stop'
$forward = @{}
if ($PSBoundParameters.ContainsKey('BundleDir')) { $forward.BundleDir = $BundleDir }
if ($PSBoundParameters.ContainsKey('OutDir')) { $forward.OutDir = $OutDir }

& (Join-Path $PSScriptRoot 'build-dist.ps1') @forward
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
