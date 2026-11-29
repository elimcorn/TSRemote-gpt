<#
.SYNOPSIS
    Removes the installed TS Remote service, program and automatic startup.
.DESCRIPTION
    Keeps identity, pairings, preferences and logs by default. -RemoveData
    removes machine and current-user TSRemote data; -AllUsers also removes
    TSRemote data in other ordinary local user profiles. Downloaded files are
    kept. Custom TSREMOTE_DATA_DIR locations are reported but never guessed.
    Use -WhatIf to review the removal without administrator rights.
.PARAMETER RemoveData
    Delete identity, pairings, configuration, preferences and logs.
.PARAMETER AllUsers
    With -RemoveData, include other local user profiles.
.PARAMETER Force
    Skip the extra confirmation for irreversible data deletion.
#>
[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [switch]$RemoveData,
    [switch]$AllUsers,
    [switch]$Force
)

. (Join-Path $PSScriptRoot 'common.ps1')

try {
    if ($AllUsers -and -not $RemoveData) { throw '-AllUsers requires -RemoveData.' }
    if (-not $WhatIfPreference) { Assert-Administrator 'Removing TS Remote' }
    $installDir = Get-TsRemoteChildPath -Base $env:ProgramFiles -Child 'TS Remote'
    $defaultExe = Get-TsRemoteChildPath -Base $installDir -Child $script:Program
    $registeredExe = Get-InstalledProgram
    $programs = @($defaultExe)
    if ($registeredExe) {
        if (-not [string]::Equals([IO.Path]::GetFileName($registeredExe), $script:Program, [StringComparison]::OrdinalIgnoreCase)) {
            throw 'The registered service does not point to tsremote.exe; inspect it before removal.'
        }
        $programs += $registeredExe
    }
    $programs = @($programs | Select-Object -Unique)
    foreach ($program in $programs) { Assert-TsRemoteRemovalPath -Path $program }

    $dataDirs = @(
        (Get-TsRemoteChildPath -Base $env:ProgramData -Child 'TSRemote'),
        (Get-TsRemoteChildPath -Base $env:LOCALAPPDATA -Child 'TSRemote')
    )
    if ($AllUsers) {
        foreach ($profile in Get-CimInstance Win32_UserProfile -Filter 'Special=False') {
            if ($profile.LocalPath) {
                $local = Join-Path ([IO.Path]::GetFullPath($profile.LocalPath)) 'AppData\Local'
                $dataDirs += Get-TsRemoteChildPath -Base $local -Child 'TSRemote'
            }
        }
    }
    $dataDirs = @($dataDirs | Select-Object -Unique)
    if ($RemoveData) {
        foreach ($dir in $dataDirs) { Assert-TsRemoteRemovalPath -Path $dir -Recursive:(-not $WhatIfPreference) }
        if (-not $Force -and -not $WhatIfPreference) {
            Write-Host 'This permanently removes TS Remote identities, pairings, settings and logs:' -ForegroundColor Yellow
            $dataDirs | ForEach-Object { Write-Host "  $_" }
            if ((Read-Host 'Type YES to delete the data') -ne 'YES') {
                throw 'Removal cancelled; nothing was changed.'
            }
        }
    }

    $service = Get-TsRemoteService
    if ($service -and $PSCmdlet.ShouldProcess($script:ServiceName, 'Stop and remove Windows service')) {
        $serviceExe = $programs | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
        if ($serviceExe) {
            $process = Start-Process -FilePath $serviceExe -ArgumentList @('service', 'uninstall') -Wait -PassThru -WindowStyle Hidden
            if ($process.ExitCode -ne 0) {
                throw "Service removal failed with exit code $($process.ExitCode)."
            }
        } else {
            if ($service.Status -ne 'Stopped') {
                Stop-Service -Name $script:ServiceName -ErrorAction Stop
                $service.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30))
            }
            Invoke-Checked -FilePath (Join-Path $env:SystemRoot 'System32\sc.exe') -Arguments @('delete', $script:ServiceName)
        }
    }

    # Remove our exact rule even after a partial or previous service removal.
    $rules = @(Get-NetFirewallRule -DisplayName $script:FirewallRule -ErrorAction SilentlyContinue)
    foreach ($rule in $rules) {
        if ($PSCmdlet.ShouldProcess($rule.DisplayName, 'Remove TS Remote firewall rule')) {
            $rule | Remove-NetFirewallRule -ErrorAction Stop
        }
    }

    # Product startup uses the service. Remove manual Run entries only when
    # their exact executable matches the installation being removed.
    foreach ($key in @('HKCU:\Software\Microsoft\Windows\CurrentVersion\Run',
                       'HKLM:\Software\Microsoft\Windows\CurrentVersion\Run',
                       'HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Run')) {
        if (Test-Path -LiteralPath $key) {
            $entry = Get-Item -LiteralPath $key
            foreach ($name in $entry.GetValueNames()) {
                $target = Get-TsRemoteCommandProgram ([string]$entry.GetValue($name))
                if ($target -and $programs -contains $target -and $PSCmdlet.ShouldProcess("$key\$name", 'Remove TS Remote automatic startup')) {
                    Remove-ItemProperty -LiteralPath $key -Name $name
                }
            }
        }
    }
    $shortcutFolders = @(
        [Environment]::GetFolderPath('Startup'),
        [Environment]::GetFolderPath('CommonStartup'),
        [Environment]::GetFolderPath('Programs'),
        [Environment]::GetFolderPath('CommonPrograms')
    )
    $shell = New-Object -ComObject WScript.Shell
    foreach ($folder in $shortcutFolders | Select-Object -Unique) {
        if ($folder -and (Test-Path -LiteralPath $folder)) {
            foreach ($shortcut in Get-ChildItem -LiteralPath $folder -Filter '*.lnk' -File -Recurse) {
                $target = $shell.CreateShortcut($shortcut.FullName).TargetPath
                if ($target -and $programs -contains $target -and $PSCmdlet.ShouldProcess($shortcut.FullName, 'Remove TS Remote shortcut')) {
                    Remove-Item -LiteralPath $shortcut.FullName -Force
                }
            }
        }
    }

    # Never stop another portable copy just because its process name matches.
    foreach ($process in Get-CimInstance Win32_Process -Filter "Name='tsremote.exe'") {
        if ($process.ExecutablePath -and $programs -contains $process.ExecutablePath -and
            $PSCmdlet.ShouldProcess("$($process.ExecutablePath) (PID $($process.ProcessId))", 'Close installed TS Remote process')) {
            Stop-Process -Id $process.ProcessId -Force -ErrorAction Stop
        }
    }
    foreach ($program in $programs) {
        if ((Test-Path -LiteralPath $program) -and $PSCmdlet.ShouldProcess($program, 'Delete installed TS Remote program')) {
            Assert-TsRemoteRemovalPath -Path $program
            Remove-Item -LiteralPath $program -Force
        }
    }
    if ((Test-Path -LiteralPath $installDir) -and
        -not (Get-ChildItem -LiteralPath $installDir -Force) -and
        $PSCmdlet.ShouldProcess($installDir, 'Delete empty installation folder')) {
        Assert-TsRemoteRemovalPath -Path $installDir
        Remove-Item -LiteralPath $installDir -Force
    }
    foreach ($dir in $dataDirs) {
        if ($RemoveData -and (Test-Path -LiteralPath $dir) -and $PSCmdlet.ShouldProcess($dir, 'Permanently delete TS Remote data')) {
            Assert-TsRemoteRemovalPath -Path $dir -Recursive
            Remove-Item -LiteralPath $dir -Recurse -Force
        } elseif (-not $RemoveData -and (Test-Path -LiteralPath $dir)) {
            Write-Host "Kept $dir (use -RemoveData to delete identities, pairings, settings and logs)."
        }
    }
    if ($env:TSREMOTE_DATA_DIR) {
        Write-Warning "Custom TSREMOTE_DATA_DIR was kept: $env:TSREMOTE_DATA_DIR"
    }
    if ($WhatIfPreference) { Write-Host 'Removal preview complete; nothing was changed.' }
    else { Write-Host 'TS Remote was removed. Downloaded/transferred files and other portable copies were kept.' -ForegroundColor Green }
    exit 0
} catch {
    Write-Host "Removal failed: $($_.Exception.Message)" -ForegroundColor Red
    exit 1
}
