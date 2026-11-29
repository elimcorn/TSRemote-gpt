<#
.SYNOPSIS
    Builds TS Remote and assembles a distributable folder.

.DESCRIPTION
    Runs the checks used for a stage build (format, clippy, tests), builds the
    release binary for x86_64-pc-windows-msvc and copies it together with the
    scripts, default configuration and versioned testing guide to dist\TSRemote-<version>-x64.
    The product is a single program, tsremote.exe.
    A SHA256SUMS.txt file is written next to the binaries.

    Assembles a unique staging folder, verifies every copied file and optional
    ZIP, then publishes the completed package. A busy old package is not killed
    or deleted; staging is retained and its path is reported.
    Needs no administrator rights and changes nothing outside the repository.

.PARAMETER SkipChecks
    Builds without running format check, clippy and tests.

.PARAMETER Zip
    Also creates dist\TSRemote-<version>-x64.zip.

.PARAMETER OutputDirectory
    Final package folder, absolute or relative to the repository. Must be inside
    the repository. Defaults to dist\TSRemote-<version>-x64; the optional ZIP
    is written alongside this folder as <OutputDirectory>.zip.
#>
[CmdletBinding()]
param(
    [switch]$SkipChecks,
    [switch]$Zip,
    [string]$OutputDirectory
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$target = 'x86_64-pc-windows-msvc'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$staging = $null
$stagingArchive = $null

function Invoke-Cargo {
    param([string[]]$Arguments)
    Write-Host "> cargo $($Arguments -join ' ')" -ForegroundColor Cyan
    & cargo @Arguments
    if ($LASTEXITCODE -ne 0) { throw "cargo $($Arguments[0]) failed with exit code $LASTEXITCODE." }
}

function Assert-WorkspaceChild {
    param([string]$Path)
    $full = [IO.Path]::GetFullPath($Path)
    $prefix = $repo.TrimEnd([IO.Path]::DirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
    if (-not $full.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Package path must be inside the repository: $full"
    }
    return $full
}

function Assert-PackageAvailable {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path)) { return }
    $item = Get-Item -LiteralPath $Path
    if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Refusing to replace a linked package path: $Path"
    }
    $files = if ($item.PSIsContainer) { @(Get-ChildItem -LiteralPath $Path -File -Recurse) } else { @($item) }
    foreach ($file in $files) {
        $probe = $null
        try {
            # ReadWrite detects a loaded executable without changing its bytes.
            $probe = [IO.File]::Open($file.FullName, [IO.FileMode]::Open, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
        }
        catch {
            throw "Old package is in use or cannot be replaced: $($file.FullName). Close programs using that package normally and rerun the build. No process was stopped. $($_.Exception.Message)"
        }
        finally { if ($null -ne $probe) { $probe.Dispose() } }
    }
}

function Verify-Staging {
    param([string]$Path, [hashtable]$Expected)
    foreach ($name in $Expected.Keys) {
        $file = Join-Path $Path $name
        if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { throw "Package file is missing: $name" }
        $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash.ToLowerInvariant()
        if ($actual -ne $Expected[$name]) { throw "Package hash mismatch: $name" }
    }
    if ((Get-Item -LiteralPath (Join-Path $Path 'tsremote.exe')).Length -eq 0) {
        throw 'Packaged tsremote.exe is empty.'
    }
}

function Verify-Archive {
    param([string]$Path, [hashtable]$Expected)
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zipFile = [IO.Compression.ZipFile]::OpenRead($Path)
    try {
        if ($zipFile.Entries.Count -ne $Expected.Count) { throw 'ZIP file count differs from the staged package.' }
        foreach ($entry in $zipFile.Entries) {
            $name = $entry.FullName.Replace([char]92, [char]47)
            if (-not $Expected.ContainsKey($name)) { throw "Unexpected ZIP entry: $name" }
            $stream = $entry.Open()
            $sha = [Security.Cryptography.SHA256]::Create()
            try {
                $actual = [BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-', '').ToLowerInvariant()
                if ($actual -ne $Expected[$name]) { throw "ZIP hash mismatch: $name" }
            }
            finally { $sha.Dispose(); $stream.Dispose() }
        }
    }
    finally { $zipFile.Dispose() }
}

function Publish-Package {
    param([string]$Stage, [string]$Destination, [string]$StageArchive, [string]$Archive, [string]$Id)
    Assert-PackageAvailable $Destination
    if ($StageArchive) { Assert-PackageAvailable $Archive }
    $backup = "$Destination.previous-$Id"
    $backupArchive = "$Archive.previous-$Id"
    $oldDirectory = $false
    $oldArchive = $false
    $newDirectory = $false
    $newArchive = $false
    try {
        if (Test-Path -LiteralPath $Destination) {
            Move-Item -LiteralPath $Destination -Destination $backup
            $oldDirectory = $true
        }
        if ($StageArchive -and (Test-Path -LiteralPath $Archive)) {
            Move-Item -LiteralPath $Archive -Destination $backupArchive
            $oldArchive = $true
        }
        Move-Item -LiteralPath $Stage -Destination $Destination
        $newDirectory = $true
        if ($StageArchive) {
            Move-Item -LiteralPath $StageArchive -Destination $Archive
            $newArchive = $true
        }
    }
    catch {
        $publishError = $_.Exception.Message
        $restoreErrors = [Collections.Generic.List[string]]::new()
        try { if ($newArchive) { Move-Item -LiteralPath $Archive -Destination $StageArchive } }
        catch { $restoreErrors.Add($_.Exception.Message) }
        try { if ($newDirectory) { Move-Item -LiteralPath $Destination -Destination $Stage } }
        catch { $restoreErrors.Add($_.Exception.Message) }
        try {
            if ($oldArchive) {
                if (Test-Path -LiteralPath $Archive) { throw "Cannot restore ZIP while its destination still exists; old ZIP retained at $backupArchive" }
                Move-Item -LiteralPath $backupArchive -Destination $Archive
            }
        }
        catch { $restoreErrors.Add($_.Exception.Message) }
        try {
            if ($oldDirectory) {
                if (Test-Path -LiteralPath $Destination) { throw "Cannot restore package while its destination still exists; old package retained at $backup" }
                Move-Item -LiteralPath $backup -Destination $Destination
            }
        }
        catch { $restoreErrors.Add($_.Exception.Message) }
        if ($restoreErrors.Count) {
            throw "Publishing failed: $publishError. Recovery needs inspection: $($restoreErrors -join '; '). Old package backup: $backup; ZIP backup: $backupArchive."
        }
        throw "Publishing failed; the previous package was restored. $publishError"
    }
    foreach ($old in @(@{ Exists = $oldDirectory; Path = $backup }, @{ Exists = $oldArchive; Path = $backupArchive })) {
        if ($old.Exists) {
            try {
                $safeOld = Assert-WorkspaceChild $old.Path
                Remove-Item -LiteralPath $safeOld -Recurse -Force
            }
            catch { Write-Warning "The new package was published, but the old backup was retained: $($old.Path). $($_.Exception.Message)" }
        }
    }
}

try {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw 'cargo was not found. Install Rust from https://rustup.rs and open a new terminal.'
    }
    Push-Location $repo
    try {
        if (-not $SkipChecks) {
            Invoke-Cargo @('fmt', '--all', '--check')
            Invoke-Cargo @('clippy', '--workspace', '--all-targets', '--locked', '--', '-D', 'warnings')
            Invoke-Cargo @('test', '--workspace', '--locked')
        }
        Invoke-Cargo @('build', '--workspace', '--release', '--locked', '--target', $target)

        $metadataText = & cargo metadata --no-deps --format-version 1 | Out-String
        if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed.' }
        $metadata = $metadataText | ConvertFrom-Json
        $version = ($metadata.packages | Where-Object { $_.name -eq 'tsremote-core' }).version
        if ($version -notmatch '^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$') { throw "Unexpected package version: $version" }
        $outDir = Join-Path $repo "target\$target\release"
        $dist = if ([string]::IsNullOrWhiteSpace($OutputDirectory)) {
            Join-Path $repo "dist\TSRemote-$version-x64"
        } elseif ([IO.Path]::IsPathRooted($OutputDirectory)) {
            $OutputDirectory
        } else { Join-Path $repo $OutputDirectory }
        $dist = Assert-WorkspaceChild $dist
        if ((Test-Path -LiteralPath $dist) -and -not (Test-Path -LiteralPath $dist -PathType Container)) {
            throw "Package destination is not a directory: $dist"
        }
        $parent = Split-Path $dist -Parent
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
        $packageId = [guid]::NewGuid().ToString('N')
        $staging = Assert-WorkspaceChild (Join-Path $parent ("." + (Split-Path $dist -Leaf) + ".staging-$packageId"))
        New-Item -ItemType Directory -Path $staging | Out-Null
        $expected = @{}

        # One program: window, command line tool, service and desktop agent.
        $binaries = @('tsremote.exe')
        foreach ($name in $binaries) {
            $source = Join-Path $outDir $name
            $expected[$name] = (Get-FileHash -Algorithm SHA256 -LiteralPath $source).Hash.ToLowerInvariant()
            Copy-Item -LiteralPath $source -Destination $staging
        }
        Copy-Item -LiteralPath (Join-Path $repo 'configs\default.toml') -Destination $staging
        Copy-Item -Path (Join-Path $PSScriptRoot '*.ps1') -Destination $staging -Exclude 'build.ps1'
        Copy-Item -LiteralPath (Join-Path $repo 'README.md') -Destination $staging
        Copy-Item -LiteralPath (Join-Path $repo 'docs\THIRD_PARTY_LICENSES.md') -Destination $staging
        Copy-Item -LiteralPath (Join-Path $repo 'installer\vendor\VirtualDisplayDriver-LICENSE.txt') -Destination $staging
        $guide = Join-Path $repo "docs\TESTING_$version.zh-CN.md"
        if (Test-Path -LiteralPath $guide) { Copy-Item -LiteralPath $guide -Destination $staging }

        foreach ($file in Get-ChildItem -LiteralPath $staging -File) {
            if (-not $expected.ContainsKey($file.Name)) {
                $expected[$file.Name] = (Get-FileHash -Algorithm SHA256 -LiteralPath $file.FullName).Hash.ToLowerInvariant()
            }
        }
        $sums = foreach ($name in ($expected.Keys | Sort-Object)) { "$($expected[$name])  $name" }
        # LF line endings, so that `sha256sum -c` accepts the file as well.
        [IO.File]::WriteAllText((Join-Path $staging 'SHA256SUMS.txt'), (($sums -join "`n") + "`n"))
        Verify-Staging $staging $expected
        $expected['SHA256SUMS.txt'] = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $staging 'SHA256SUMS.txt')).Hash.ToLowerInvariant()
        $archive = "$dist.zip"
        if ($Zip) {
            $stagingArchive = "$staging.zip"
            Compress-Archive -Path (Join-Path $staging '*') -DestinationPath $stagingArchive
            Verify-Archive $stagingArchive $expected
        }
        Publish-Package $staging $dist $stagingArchive $archive $packageId

        Write-Host ''
        Write-Host "Built TS Remote $version" -ForegroundColor Green
        Get-ChildItem -LiteralPath $dist -Filter '*.exe' | ForEach-Object {
            '{0,-24} {1,10:N0} bytes' -f $_.Name, $_.Length
        }
        Write-Host "Output: $dist"

        if ($Zip) {
            $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $archive).Hash.ToLower()
            Write-Host "Archive: $archive"
            Write-Host "SHA256:  $hash"
        }
    }
    finally {
        Pop-Location
    }
    exit 0
}
catch {
    Write-Host "Build failed: $($_.Exception.Message)" -ForegroundColor Red
    if ($staging -and (Test-Path -LiteralPath $staging)) { Write-Host "Retained staging package: $staging" -ForegroundColor Yellow }
    if ($stagingArchive -and (Test-Path -LiteralPath $stagingArchive)) { Write-Host "Retained staging ZIP: $stagingArchive" -ForegroundColor Yellow }
    exit 1
}
