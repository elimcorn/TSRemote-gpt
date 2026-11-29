<#
.SYNOPSIS
    Stops the TS Remote Windows service. Open sessions are closed.
#>
[CmdletBinding()]
param()

. (Join-Path $PSScriptRoot 'common.ps1')

try {
    Assert-Administrator 'Stopping the TS Remote service'
    $service = Get-TsRemoteService
    if (-not $service) {
        throw 'The TS Remote service is not installed.'
    }
    if ($service.Status -eq 'Stopped') {
        Write-Host 'The TS Remote service is already stopped.'
        exit 0
    }
    Stop-Service -Name $script:ServiceName -Force
    $service.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30))
    Write-Host 'The TS Remote service is stopped.' -ForegroundColor Green
    exit 0
}
catch {
    Write-Host "Could not stop the service: $($_.Exception.Message)" -ForegroundColor Red
    exit 1
}
