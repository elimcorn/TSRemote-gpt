<#
.SYNOPSIS
    Starts the TS Remote Windows service.
#>
[CmdletBinding()]
param()

. (Join-Path $PSScriptRoot 'common.ps1')

try {
    Assert-Administrator 'Starting the TS Remote service'
    $service = Get-TsRemoteService
    if (-not $service) {
        throw 'The TS Remote service is not installed. Run install.ps1 first.'
    }
    if ($service.Status -eq 'Running') {
        Write-Host 'The TS Remote service is already running.'
        exit 0
    }
    Start-Service -Name $script:ServiceName
    $service.WaitForStatus('Running', [TimeSpan]::FromSeconds(30))
    Write-Host 'The TS Remote service is running.' -ForegroundColor Green
    exit 0
}
catch {
    Write-Host "Could not start the service: $($_.Exception.Message)" -ForegroundColor Red
    Write-Host 'See the log in %ProgramData%\TSRemote\logs and run: tsremote diagnostics'
    exit 1
}
