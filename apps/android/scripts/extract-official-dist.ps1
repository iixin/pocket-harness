<#
.SYNOPSIS
Extracts the official DSH Web shell (dist/) and the client-module bundles it
boots from the local desktop install's app.asar into a generated asset dir.

.DESCRIPTION
Produces `android/app/build/generated/apk/official/` (a Gradle build output that
is never committed):

    official/BUILD.json                    (stamp: rev + counts, read by the app)
    official/dist/**                       (dsh-web-frontend/dist verbatim)
    official/modules/dsh/node_modules/**   (per client module: lib/client.js and its runtime assets)

`libdsh_host_android.so` reads this tree after the app copies it to
`filesDir/rhost/official` (see OfficialAssets.java). `android/app/build.gradle`
adds `build/generated/apk` as an extra asset root, so this tree lands at
`assets/official/**` in the APK. Nothing official lives in the source tree, so a
clean checkout builds by extracting from the machine's DSH install.

The asar path defaults to the per-user DSH install under `%LOCALAPPDATA%`; pass
`-AsarPath` to build against another install (another machine, a portable copy).

The client-module set is derived from the asar itself: every package under
`dsh/node_modules/` that ships `lib/client.js` or `lib/client.browser.js` — the
two paths the Rust Host probes for `??<id>/client.js` — is extracted. A DSH
upgrade therefore cannot leave a module behind, and no checked-in module table
(and no sibling-repo path) is needed.
#>
param(
    [string]$AsarPath,
    [string]$OutDir
)

$ErrorActionPreference = 'Stop'

if (-not $AsarPath) {
    if (-not $env:LOCALAPPDATA) {
        throw '未找到本机 DSH 安装（LOCALAPPDATA 为空），请用 -AsarPath 指定 app.asar'
    }
    $AsarPath = Join-Path $env:LOCALAPPDATA 'Programs\DeepSeek Harness\resources\app.asar'
}
if (-not $OutDir) {
    # Build output on purpose: it lives under android/app/build/ (gitignored,
    # cleaned by Gradle), and `generated/apk` is the asset root build.gradle
    # merges, so a stale shell can never be mistaken for a source asset.
    $OutDir = Join-Path $PSScriptRoot '..\app\build\generated\apk\official'
}

$OutDir = [IO.Path]::GetFullPath($OutDir)
if (-not (Test-Path -LiteralPath $AsarPath)) {
    throw "未找到本机 DSH 安装: $AsarPath（请用 -AsarPath 指定 app.asar）"
}

Write-Host "asar : $AsarPath ($((Get-Item -LiteralPath $AsarPath).Length) bytes)"
Write-Host "out  : $OutDir"

# ---------------------------------------------------------------- asar header
$file = [IO.File]::OpenRead($AsarPath)
try {
    $header = New-Object byte[] 16
    [void]$file.Read($header, 0, 16)
    $headerSize = [BitConverter]::ToUInt32($header, 4)
    $jsonSize = [BitConverter]::ToUInt32($header, 12)
    $json = New-Object byte[] $jsonSize
    [void]$file.Read($json, 0, $jsonSize)
    $root = [Text.Encoding]::UTF8.GetString($json) | ConvertFrom-Json -Depth 200
    $dataStart = [int64](8 + $headerSize)
    Write-Host "header: size=$headerSize json=$jsonSize dataStart=$dataStart"

    $entries = [Collections.Generic.Dictionary[string, object]]::new([StringComparer]::Ordinal)
    function Walk($node, [string]$prefix) {
        foreach ($prop in $node.files.PSObject.Properties) {
            $name = $prop.Name
            $child = $prop.Value
            if ($null -ne $child.PSObject.Properties['files']) {
                Walk $child "$prefix$name/"
            } else {
                $entries["$prefix$name"] = [pscustomobject]@{
                    Size     = [int64]$child.size
                    Offset   = if ($null -ne $child.offset) { [int64]$child.offset } else { -1 }
                    Unpacked = ($null -ne $child.PSObject.Properties['unpacked'] -and [bool]$child.unpacked)
                }
            }
        }
    }
    Walk $root ''

    # Reads one archived file (unpacked entries fall back to app.asar.unpacked).
    function Read-EntryBytes([string]$path) {
        $entry = $entries[$path]
        if ($null -eq $entry) { return $null }
        if ($entry.Unpacked) {
            $unpacked = Join-Path ([IO.Path]::GetDirectoryName($AsarPath)) 'app.asar.unpacked'
            $from = Join-Path $unpacked $path
            if (-not (Test-Path -LiteralPath $from)) { return $null }
            return [IO.File]::ReadAllBytes($from)
        }
        $buffer = New-Object byte[] $entry.Size
        [void]$file.Seek(($dataStart + $entry.Offset), [IO.SeekOrigin]::Begin)
        $read = 0
        while ($read -lt $buffer.Length) {
            $n = $file.Read($buffer, $read, $buffer.Length - $read)
            if ($n -le 0) { throw "short read on $path" }
            $read += $n
        }
        return $buffer
    }

    # ------------------------------------------------------------ selection
    $distPrefix = 'dsh/node_modules/@deepseek-ai/dsh-web-frontend/dist/'
    if (-not $entries.Keys.Where({ $_.StartsWith($distPrefix, [StringComparison]::Ordinal) }, 'First').Count) {
        throw "app.asar has no $distPrefix — is this really the DSH install? ($AsarPath)"
    }

    # Module ids: any package that ships a client bundle at a path the Rust Host
    # resolves for `??<id>/client.js` (see crates/crates/host/src/modules.rs `asar_candidates`).
    $clientPattern = '^dsh/node_modules/(?<id>@[^/]+/[^/]+|[^/]+)/lib/client(?:\.browser)?\.js$'
    $idSet = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($path in $entries.Keys) {
        $m = [regex]::Match($path, $clientPattern)
        if ($m.Success) { [void]$idSet.Add($m.Groups['id'].Value) }
    }
    Write-Host "module ids with a client bundle: $($idSet.Count)"

    $selected = [Collections.Generic.List[object]]::new()
    foreach ($kv in $entries.GetEnumerator()) {
        $path = $kv.Key
        $e = $kv.Value
        if ($path.StartsWith($distPrefix, [StringComparison]::Ordinal)) {
            $rel = $path.Substring($distPrefix.Length)
            # Trimmed on purpose: `assets/langs` are Shiki syntax-highlighting
            # grammars (59 files, ~3.0 MiB), imported lazily per code language.
            # They are not UI locales, so dropping them only means code blocks
            # fall back to plain text; the shell itself never loads them.
            if ($rel.StartsWith('assets/langs/', [StringComparison]::Ordinal)) { continue }
            $selected.Add([pscustomobject]@{
                    Source = $path; Target = "dist/$rel"; Entry = $e; Kind = 'dist'
                })
            continue
        }
        if (-not $path.StartsWith('dsh/node_modules/', [StringComparison]::Ordinal)) { continue }
        $rest = $path.Substring('dsh/node_modules/'.Length)
        $id = $null
        $afterId = $null
        if ($rest.StartsWith('@')) {
            $parts = $rest.Split('/', 3)
            if ($parts.Count -lt 3) { continue }
            $id = "$($parts[0])/$($parts[1])"
            $afterId = $parts[2]
        } else {
            $slash = $rest.IndexOf('/')
            if ($slash -lt 0) { continue }
            $id = $rest.Substring(0, $slash)
            $afterId = $rest.Substring($slash + 1)
        }
        if (-not $idSet.Contains($id)) { continue }
        # Trimmed on purpose: the settings-account onboarding illustrations
        # (8 webp files, ~2.3 MiB) are only shown by that settings panel.
        if ($afterId -like 'lib/assets/onboarding-*.webp') { continue }
        $keep = $afterId -eq 'lib/client.js' -or $afterId -eq 'lib/client.browser.js' -or
                $afterId.StartsWith('assets/', [StringComparison]::Ordinal) -or
                $afterId.StartsWith('lib/assets/', [StringComparison]::Ordinal)
        if (-not $keep) { continue }
        $selected.Add([pscustomobject]@{
                Source = $path; Target = "modules/$path"; Entry = $e; Kind = 'module'
            })
    }

    $distBytes = [int64]0
    $moduleBytes = [int64]0
    $distCount = 0
    $moduleCount = 0
    foreach ($item in $selected) {
        if ($item.Kind -eq 'dist') { $distBytes += $item.Entry.Size; $distCount++ }
        else { $moduleBytes += $item.Entry.Size; $moduleCount++ }
    }
    Write-Host ("selected dist={0} files/{1} bytes  modules={2} files/{3} bytes" -f
        $distCount, $distBytes, $moduleCount, $moduleBytes)

    # Which release this shell came from: the frontend package's own version.
    $frontendPkg = Read-EntryBytes 'dsh/node_modules/@deepseek-ai/dsh-web-frontend/package.json'
    $releaseVersion = $null
    if ($frontendPkg) {
        $releaseVersion = try { ([Text.Encoding]::UTF8.GetString($frontendPkg) | ConvertFrom-Json).version } catch { $null }
    }

    # remove a previous extraction so removed files do not linger
    if (Test-Path -LiteralPath $OutDir) { Remove-Item -LiteralPath $OutDir -Recurse -Force }
    [void](New-Item -ItemType Directory -Path $OutDir -Force)

    $progress = 0
    foreach ($item in $selected) {
        $target = Join-Path $OutDir $item.Target
        $dir = [IO.Path]::GetDirectoryName($target)
        if (-not (Test-Path -LiteralPath $dir)) { [void](New-Item -ItemType Directory -Path $dir -Force) }
        if ($item.Entry.Unpacked) {
            $unpacked = Join-Path ([IO.Path]::GetDirectoryName($AsarPath)) 'app.asar.unpacked'
            $from = Join-Path $unpacked $item.Source
            Copy-Item -LiteralPath $from -Destination $target -Force
        } else {
            [IO.File]::WriteAllBytes($target, (Read-EntryBytes $item.Source))
        }
        $progress++
        if ($progress % 25 -eq 0) { Write-Host "  $progress/$($selected.Count) files" }
    }
} finally {
    $file.Dispose()
}

# ---------------------------------------------------------------- build stamp
$hashInput = ($selected | Sort-Object Target | ForEach-Object { "$($_.Target):$($_.Entry.Size)" }) -join "`n"
$sha = [Security.Cryptography.SHA1]::Create()
$revBytes = $sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($hashInput))
$rev = -join ($revBytes | ForEach-Object { $_.ToString('x2') })
$build = [ordered]@{
    schema      = 1
    rev         = $rev
    # Provenance is recorded relative to the desktop install, never as an
    # absolute local path: `app.asar#<inner path>` identifies both the archive
    # and the tree inside it that everything here was extracted from.
    builtFrom   = 'app.asar#' + $distPrefix.TrimEnd('/')
    builtAt     = (Get-Date).ToString('o')
    release     = @{ version = $releaseVersion }
    moduleIds   = $idSet.Count
    distFiles   = $distCount
    distBytes   = $distBytes
    moduleFiles = $moduleCount
    moduleBytes = $moduleBytes
    totalFiles  = $selected.Count
    totalBytes  = ($distBytes + $moduleBytes)
}
$jsonOut = $build | ConvertTo-Json -Depth 5
[IO.File]::WriteAllText((Join-Path $OutDir 'BUILD.json'), $jsonOut, (New-Object Text.UTF8Encoding($false)))
Write-Host "BUILD.json rev=$rev release=$releaseVersion"
Write-Host ("extracted total {0:N1} MiB into {1}" -f (($distBytes + $moduleBytes) / 1MB), $OutDir)
