<#
.SYNOPSIS
    Installs TS Remote on this computer.

.DESCRIPTION
    Thin wrapper around `tsremote.exe service install`, for people who prefer
    a script. The same can be done from the window ("Install as Windows
    service...") or by hand from an elevated prompt:

        tsremote.exe service install --firewall

    That command copies tsremote.exe to %ProgramFiles%\TS Remote, registers
    the Windows service "TSRemoteService" (LocalSystem, automatic start,
    restart on failure), optionally adds one inbound Windows Firewall rule
    limited to Tailscale addresses, and starts the service.

    Nothing else is changed: no Tailscale setting, no security feature, no
    router port.

.PARAMETER Source
    Directory containing tsremote.exe. Detected automatically.

.PARAMETER AddFirewallRule
    Also allow inbound UDP for TS Remote from Tailscale addresses. Without
    it, Windows Firewall may block connections from other devices.

.PARAMETER NoStart
    Registers the service without starting it.
#>
[CmdletBinding()]
param(
    [string]$Source,
    [switch]$AddFirewallRule,
    [switch]$NoStart
)

. (Join-Path $PSScriptRoot 'common.ps1')

try {
    Assert-Windows64
    Assert-Administrator 'Installing TS Remote'
    $exe = Join-Path (Resolve-SourceDir $Source) $script:Program
    $arguments = @('service', 'install')
    if ($AddFirewallRule) { $arguments += '--firewall' }
    if ($NoStart) { $arguments += '--no-start' }
    # Start-Process -Wait: tsremote.exe is a GUI-subsystem program, which a
    # shell does not wait for by itself.
    $process = Start-Process -FilePath $exe -ArgumentList $arguments -Wait -PassThru -WindowStyle Hidden
    if ($process.ExitCode -ne 0) {
        throw "'tsremote.exe $($arguments -join ' ')' failed with exit code $($process.ExitCode)."
    }
    $installed = Join-Path $script:DefaultInstallDir $script:Program
    Write-Host 'TS Remote is installed.' -ForegroundColor Green
    Write-Host "  Program:  $installed   (double-click to open the window)"
    Write-Host '  Data:     %ProgramData%\TSRemote (device identity, paired devices, logs)'
    if (-not $AddFirewallRule) {
        Write-Host '  No firewall rule was added. If other devices cannot connect, run again with -AddFirewallRule.'
    }
    exit 0
}
catch {
    Write-Host "Installation failed: $($_.Exception.Message)" -ForegroundColor Red
    exit 1
}
