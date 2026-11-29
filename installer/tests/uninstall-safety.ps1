# Read-only parser/path regression checks; never stops or removes TS Remote.
[CmdletBinding()]
param()
. (Join-Path $PSScriptRoot '../scripts/common.ps1')

foreach ($name in @('common.ps1', 'uninstall.ps1')) {
    $tokens = $null
    $parseErrors = $null
    [void][Management.Automation.Language.Parser]::ParseFile(
        (Join-Path $PSScriptRoot "../scripts/$name"), [ref]$tokens, [ref]$parseErrors)
    if ($parseErrors.Count) { throw ($parseErrors | Out-String) }
}

$separator = [string][char]92
$base = [IO.Path]::GetFullPath($env:TEMP)
$child = Get-TsRemoteChildPath -Base $base -Child 'TSRemote'
if ([IO.Path]::GetDirectoryName($child) -ne $base.TrimEnd([char]92)) {
    throw 'The data path did not remain inside its intended parent.'
}
foreach ($unsafeChild in @('.', '..', ('..' + $separator + 'outside'), 'nested/child')) {
    $rejected = $false
    try { Get-TsRemoteChildPath -Base $base -Child $unsafeChild | Out-Null }
    catch { $rejected = $true }
    if (-not $rejected) { throw "Unsafe child was accepted: $unsafeChild" }
}
foreach ($unsafePath in @('.', 'relative', 'C:', [IO.Path]::GetPathRoot($base))) {
    $rejected = $false
    try { Assert-TsRemoteRemovalPath -Path $unsafePath }
    catch { $rejected = $true }
    if (-not $rejected) { throw "Unsafe removal path was accepted: $unsafePath" }
}

$program = Join-Path $env:ProgramFiles 'TS Remote/tsremote.exe'
$command = [string][char]34 + $program + [char]34 + ' service run'
if ((Get-TsRemoteCommandProgram $command) -ne [IO.Path]::GetFullPath($program)) {
    throw 'A quoted service executable path was not preserved.'
}
if ($null -ne (Get-TsRemoteCommandProgram 'tsremote.exe service run')) {
    throw 'A relative service executable path was accepted.'
}
if ($null -ne (Get-TsRemoteCommandProgram ([string][char]34 + $program))) {
    throw 'An unterminated quoted command was accepted.'
}
Write-Output 'PASS: uninstall script syntax, absolute target boundaries and executable parsing.'
