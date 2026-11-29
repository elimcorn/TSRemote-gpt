# Read-only installer verification. Does not execute installation or request UAC.
[CmdletBinding()]
param([string]$RepositoryRoot)
$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($RepositoryRoot)) { $RepositoryRoot = Split-Path (Split-Path $PSScriptRoot -Parent) -Parent }
$script = Join-Path $RepositoryRoot 'installer\scripts\install-virtual-display.ps1'
$zip = Join-Path $RepositoryRoot 'installer\vendor\VirtualDisplayDriver-25.7.23.zip'
$errors = $null
[void][Management.Automation.Language.Parser]::ParseFile($script, [ref]$null, [ref]$errors)
if ($errors.Count) { throw ($errors | Out-String) }
if ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ne 'E24210692B442B39AF763536330CE78B423F19342B7A7792C26DE3944E418B3A') { throw 'Unexpected driver package.' }
$source = Get-Content -LiteralPath $script -Raw
$csharp = [regex]::Match($source, "(?s)Add-Type -TypeDefinition @'\r?\n(.*?)\r?\n'@").Groups[1].Value
if (-not $csharp.Contains('SetupDiCallClassInstaller(0x19')) { throw 'Missing root device registration.' }
if (-not $source.Contains("HardwareID -contains 'Root\MttVDD'")) { throw 'Existing driver matching must use hardware ID.' }
if (-not $source.Contains("'Global\TSRemote-VirtualDisplayInstall'") -or -not $source.Contains('$installMutex.WaitOne(0)') -or -not $source.Contains('$installMutex.ReleaseMutex()')) { throw 'The elevated installer must hold its own machine-wide installation mutex.' }
if ($source -match 'Import-Certificate|bcdedit|testsigning') { throw 'Installer must not weaken signature or root trust.' }
if (-not ('TSRemoteVddSetup' -as [type])) { Add-Type -TypeDefinition $csharp }
if ([Environment]::Is64BitProcess -and [Runtime.InteropServices.Marshal]::SizeOf([type][TSRemoteVddSetup+Device]) -ne 32) { throw 'Invalid SP_DEVINFO_DATA layout.' }
if ([TSRemoteVddSetup]::CompleteUpdate($false, $false, 259, $true)) { throw 'An already-current driver must not request a reboot.' }
if (-not [TSRemoteVddSetup]::CompleteUpdate($true, $true, 0, $true)) { throw 'A successful update must preserve the Windows reboot result.' }
foreach ($case in @(@($true, 259), @($false, 5), @($false, -536870334))) {
    $failure = $null
    try { [void][TSRemoteVddSetup]::CompleteUpdate($false, $case[0], $case[1], $false) }
    catch { $failure = $_.Exception }
    if (-not $failure) { throw 'A failed new-device install or genuine driver error must not be ignored.' }
    while ($failure.InnerException) { $failure = $failure.InnerException }
    if ($failure.Message -notmatch 'Install virtual display driver:.*0x[0-9A-F]{8}') { throw 'Driver failure must retain its stage and Windows error code.' }
}
Add-Type -AssemblyName System.IO.Compression.FileSystem
$archive = [IO.Compression.ZipFile]::OpenRead($zip)
$temp = Join-Path ([IO.Path]::GetTempPath()) ('TSRemote-Vdd-Verify-' + [Guid]::NewGuid().ToString('N'))
try {
    New-Item -ItemType Directory -Path $temp | Out-Null
    $entry = $archive.Entries | Where-Object { $_.FullName -match '(^|/)mttvdd\.cat$' } | Select-Object -First 1
    if (-not $entry) { throw 'Missing driver catalog.' }
    $cat = Join-Path $temp 'mttvdd.cat'
    [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $cat)
    if ((Get-AuthenticodeSignature -LiteralPath $cat).Status -ne 'Valid') { throw 'Catalog signature invalid.' }
} finally {
    $archive.Dispose()
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
}
Write-Output 'Virtual display installer parse, native declarations, pinned package and catalog signature verified; no installation executed.'
