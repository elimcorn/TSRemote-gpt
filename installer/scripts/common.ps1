# Shared helpers for the TS Remote scripts. Dot-source this file.

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$script:ServiceName = 'TSRemoteService'
$script:Program = 'tsremote.exe'
$script:DefaultInstallDir = Join-Path $env:ProgramFiles 'TS Remote'
$script:FirewallRule = 'TS Remote (QUIC, Tailscale addresses)'

function Test-TsRemoteAbsolutePath {
    param([string]$Path)
    # Compatible with Windows PowerShell 5.1 as well as PowerShell 7.
    if ([string]::IsNullOrWhiteSpace($Path)) { return $false }
    if ($Path -match '^[A-Za-z]:[/\\]') { return $true }
    if ($Path.StartsWith('\\')) {
        $parts = $Path.Substring(2).Split([char]92)
        return $parts.Length -ge 2 -and $parts[0].Length -gt 0 -and $parts[1].Length -gt 0
    }
    return $false
}

# Build a direct child, never a drive, relative path or unexpected parent.
function Get-TsRemoteChildPath {
    param([Parameter(Mandatory)][string]$Base, [Parameter(Mandatory)][string]$Child)
    if (-not (Test-TsRemoteAbsolutePath $Base) -or
        [IO.Path]::IsPathRooted($Child) -or $Child -in @('', '.', '..') -or
        $Child.Contains('\') -or $Child.Contains('/')) {
        throw 'Refusing an unsafe TS Remote removal path.'
    }
    $parent = [IO.Path]::GetFullPath($Base).TrimEnd('\', '/')
    $target = [IO.Path]::GetFullPath((Join-Path $parent $Child))
    if (-not [string]::Equals([IO.Path]::GetDirectoryName($target), $parent, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Refusing a path outside $parent."
    }
    return $target
}

# Reject junctions/symlinks in ancestors and in recursive deletion targets.
function Assert-TsRemoteRemovalPath {
    param([Parameter(Mandatory)][string]$Path, [switch]$Recursive)
    $absolute = [IO.Path]::GetFullPath($Path)
    if (-not (Test-TsRemoteAbsolutePath $Path) -or
        [string]::Equals($absolute.TrimEnd('\'), [IO.Path]::GetPathRoot($absolute).TrimEnd('\'), [StringComparison]::OrdinalIgnoreCase)) {
        throw "Refusing unsafe removal target $Path."
    }
    $cursor = $absolute
    while ($cursor) {
        if (Test-Path -LiteralPath $cursor) {
            $item = Get-Item -LiteralPath $cursor -Force
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
                throw "Refusing removal through a symbolic link or junction: $cursor."
            }
        }
        $cursor = [IO.Path]::GetDirectoryName($cursor)
    }
    if ($Recursive -and (Test-Path -LiteralPath $absolute)) {
        foreach ($item in Get-ChildItem -LiteralPath $absolute -Recurse -Force) {
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
                throw "Refusing recursive removal containing a symbolic link or junction: $($item.FullName)."
            }
        }
    }
}

function Get-TsRemoteCommandProgram {
    param([string]$CommandLine)
    if ([string]::IsNullOrWhiteSpace($CommandLine)) { return $null }
    $value = [Environment]::ExpandEnvironmentVariables($CommandLine.Trim())
    if ($value.StartsWith('"')) {
        $end = $value.IndexOf('"', 1)
        if ($end -lt 2) { return $null }
        $value = $value.Substring(1, $end - 1)
    } elseif ($value -match '^(.*?\.exe)(?:\s|$)') {
        $value = $Matches[1]
    } else { return $null }
    if (-not (Test-TsRemoteAbsolutePath $value)) { return $null }
    return [IO.Path]::GetFullPath($value)
}

function Test-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Assert-Administrator {
    param([string]$Action)
    if (-not (Test-Administrator)) {
        throw ("$Action requires administrator rights. " +
            "Right-click PowerShell, choose 'Run as administrator' and run the script again.")
    }
}

function Assert-Windows64 {
    if (-not [Environment]::Is64BitOperatingSystem) {
        throw 'TS Remote supports 64-bit Windows 10/11 only.'
    }
    if ([Environment]::OSVersion.Version.Major -lt 10) {
        throw 'TS Remote supports Windows 10/11 only.'
    }
}

# Runs a program and fails when it exits with a non-zero code.
function Invoke-Checked {
    param([string]$FilePath, [string[]]$Arguments)
    & $FilePath @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "'$FilePath $($Arguments -join ' ')' failed with exit code $LASTEXITCODE."
    }
}

# Directory that holds the binaries to install: an explicit path, the
# directory of the scripts (release package), or the Cargo release output.
function Resolve-SourceDir {
    param([string]$Source)
    $candidates = @()
    if ($Source) { $candidates += $Source }
    $candidates += $PSScriptRoot
    $candidates += (Join-Path $PSScriptRoot '..')
    $repo = Join-Path $PSScriptRoot '..\..'
    $candidates += (Join-Path $repo 'target\x86_64-pc-windows-msvc\release')
    $candidates += (Join-Path $repo 'target\release')
    foreach ($dir in $candidates) {
        if (Test-Path -LiteralPath (Join-Path $dir $script:Program)) {
            return (Resolve-Path -LiteralPath $dir).Path
        }
    }
    throw ("tsremote.exe was not found. Build it first " +
        "(installer\scripts\build.ps1) or pass -Source <directory>.")
}

function Get-TsRemoteService {
    return Get-Service -Name $script:ServiceName -ErrorAction SilentlyContinue
}

# Path of the installed program, from the service registration
# ("C:\...\tsremote.exe" service run).
function Get-InstalledProgram {
    $service = Get-CimInstance Win32_Service -Filter "Name='$($script:ServiceName)'" -ErrorAction SilentlyContinue
    if (-not $service) { return $null }
    return Get-TsRemoteCommandProgram $service.PathName
}
