<#
.SYNOPSIS
    Builds the TS Remote MSI package with the WiX Toolset.

.DESCRIPTION
    Requires the WiX command line tool (v4 or later):

        dotnet tool install --global wix

    The script does not install anything itself. It builds
    dist\TSRemote-<version>-x64.msi from the release binaries, which must have
    been built first (installer\scripts\build.ps1).

.PARAMETER SourceDir
    Directory containing the release binaries.
#>
[CmdletBinding()]
param(
    [string]$SourceDir
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

try {
    $repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
    if (-not $SourceDir) { $SourceDir = Join-Path $repo 'target\x86_64-pc-windows-msvc\release' }
    $SourceDir = (Resolve-Path -LiteralPath $SourceDir).Path

    if (-not (Get-Command wix -ErrorAction SilentlyContinue)) {
        throw ("The WiX Toolset was not found. Install it with " +
            "'dotnet tool install --global wix' (needs the .NET SDK) and open a new terminal.")
    }
    if (-not (Test-Path -LiteralPath (Join-Path $SourceDir 'tsremote.exe'))) {
        throw "tsremote.exe is missing in $SourceDir. Run installer\scripts\build.ps1 first."
    }

    Push-Location $repo
    try {
        $metadata = (& cargo metadata --no-deps --format-version 1 | ConvertFrom-Json)
        $version = ($metadata.packages | Where-Object { $_.name -eq 'tsremote-core' }).version
    }
    finally { Pop-Location }

    $dist = Join-Path $repo 'dist'
    New-Item -ItemType Directory -Force -Path $dist | Out-Null
    $msi = Join-Path $dist "TSRemote-$version-x64.msi"

    Push-Location $PSScriptRoot
    try {
        & wix build -arch x64 -d "SourceDir=$SourceDir" -d "ProductVersion=$version" -o $msi 'Package.wxs'
        if ($LASTEXITCODE -ne 0) { throw "wix build failed with exit code $LASTEXITCODE." }
    }
    finally { Pop-Location }

    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $msi).Hash.ToLower()
    Write-Host "Built $msi" -ForegroundColor Green
    Write-Host "SHA256: $hash"
    exit 0
}
catch {
    Write-Host "MSI build failed: $($_.Exception.Message)" -ForegroundColor Red
    exit 1
}
