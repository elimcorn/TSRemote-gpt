<# Change the monitor count of the pinned, already installed virtual display driver.

The driver creates as many virtual monitors as vdd_settings.xml asks for. Its
configuration is read when the adapter starts, so the device is restarted after
the file is written. Only the count is edited: every other setting, resolution
and option of the existing file is preserved.

This script never installs the driver and never removes the device. It runs in
the controlled computer's background (LocalSystem) or under an explicit
administrator prompt. Messages stay ASCII: the caller writes the user-facing
text, so this file needs no specific code page.
#>
[CmdletBinding()]
param(
    [ValidateSet('add', 'remove', 'mode')][string]$Action,
    [int]$MaxMonitors = 4,
    [int]$Width = 0,
    [int]$Height = 0,
    [string]$ResultPath
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$written = $false
try {
    $principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Changing the virtual display needs administrator permission on the controlled computer.'
    }
    $key = 'HKLM:\SOFTWARE\MikeTheTech\VirtualDisplayDriver'
    $existing = Get-ItemProperty -LiteralPath $key -Name VDDPATH -ErrorAction SilentlyContinue
    $settingsDir = if ($existing -and $existing.VDDPATH) { [string]$existing.VDDPATH } else {
        $candidates = @(
            (Join-Path $env:ProgramData 'TSRemote\VirtualDisplayDriver'),
            (Join-Path $env:SystemDrive 'VirtualDisplayDriver')
        )
        $candidates | Where-Object { Test-Path -LiteralPath (Join-Path $_ 'vdd_settings.xml') } | Select-Object -First 1
    }
    if ([string]::IsNullOrWhiteSpace($settingsDir)) {
        throw 'The virtual display driver is not installed on this computer; install it first.'
    }
    $settings = Join-Path $settingsDir 'vdd_settings.xml'
    if (-not (Test-Path -LiteralPath $settings)) {
        throw "The virtual display settings file is missing: $settings"
    }
    $document = [xml](Get-Content -LiteralPath $settings -Raw)
    $node = $document.SelectSingleNode('/vdd_settings/monitors/count')
    if (-not $node) {
        if (-not $document.SelectSingleNode('/vdd_settings/monitors')) {
            $monitors = $document.CreateElement('monitors')
            $document.DocumentElement.AppendChild($monitors) | Out-Null
        }
        $node = $document.CreateElement('count')
        $node.InnerText = '1'
        $document.SelectSingleNode('/vdd_settings/monitors').AppendChild($node) | Out-Null
    }
    $current = 0
    if (-not [int]::TryParse($node.InnerText.Trim(), [ref]$current)) { $current = 1 }
    if ($current -lt 0) { $current = 0 }
    $devices = @(Get-PnpDevice -Class Display -PresentOnly -ErrorAction Stop |
        Where-Object { $_.HardwareID -contains 'Root\MttVDD' })
    if ($devices.Count -eq 0) {
        throw 'The virtual display device is not present; repair the driver on this computer first.'
    }
    $anyEnabled = @($devices | Where-Object { $_.Status -eq 'OK' }).Count -gt 0
    if ($Action -eq 'mode') {
        # The driver only offers the resolutions written to its settings file.
        # Add the exact mode the controlling device needs, keep every existing
        # entry, and restart the adapter so Windows enumerates it.
        if ($Width -lt 320 -or $Height -lt 200 -or $Width -gt 16384 -or $Height -gt 16384) {
            throw "Unsupported resolution ${Width}x${Height}."
        }
        $resolutions = $document.SelectSingleNode('/vdd_settings/resolutions')
        if (-not $resolutions) {
            $resolutions = $document.CreateElement('resolutions')
            $document.DocumentElement.AppendChild($resolutions) | Out-Null
        }
        $existing = $false
        foreach ($entry in $resolutions.SelectNodes('resolution')) {
            $wNode = $entry.SelectSingleNode('width')
            $hNode = $entry.SelectSingleNode('height')
            if (-not $wNode -or -not $hNode) { continue }
            $w = 0; $h = 0
            [void][int]::TryParse($wNode.InnerText.Trim(), [ref]$w)
            [void][int]::TryParse($hNode.InnerText.Trim(), [ref]$h)
            if ($w -eq $Width -and $h -eq $Height) { $existing = $true }
        }
        if (-not $existing) {
            $entry = $document.CreateElement('resolution')
            foreach ($pair in @(@('width', $Width), @('height', $Height))) {
                $child = $document.CreateElement($pair[0])
                $child.InnerText = [string]$pair[1]
                $entry.AppendChild($child) | Out-Null
            }
            $rate = $document.CreateElement('refresh_rate')
            $rate.InnerText = '60'
            $entry.AppendChild($rate) | Out-Null
            $resolutions.AppendChild($entry) | Out-Null
        }
        $document.Save($settings)
        $written = $true
        $target = $current
    } else {
        $activeCurrent = if ($anyEnabled) { $current } else { 0 }
        if ($Action -eq 'add') {
            $target = $activeCurrent + 1
            if ($target -gt $MaxMonitors) { throw "The virtual display driver keeps at most $MaxMonitors monitors." }
        } else {
            if (-not $anyEnabled -and $current -eq 0) {
                throw 'The virtual display driver already has 0 monitor(s).'
            }
            $target = [Math]::Max(0, $activeCurrent - 1)
        }
        $node.InnerText = [string]$target
        $document.Save($settings)
        $written = $true
    }

    # The count is read when the adapter starts, so restart every virtual
    # adapter instance that is present on this computer.
    foreach ($device in $devices) {
        if ($target -eq 0) {
            Disable-PnpDevice -InstanceId $device.InstanceId -Confirm:$false -ErrorAction Stop
            continue
        }
        $done = $false
        if ($device.Status -ne 'OK') {
            try {
                Enable-PnpDevice -InstanceId $device.InstanceId -Confirm:$false -ErrorAction Stop
                $done = $true
            } catch { $done = $false }
        }
        if (-not $done) {
            try {
                & "$env:WINDIR\System32\pnputil.exe" /restart-device "$($device.InstanceId)" | Out-Null
                $done = $LASTEXITCODE -eq 0
            } catch { $done = $false }
        }
        if (-not $done) {
            try {
                Disable-PnpDevice -InstanceId $device.InstanceId -Confirm:$false -ErrorAction Stop
                Start-Sleep -Milliseconds 600
                Enable-PnpDevice -InstanceId $device.InstanceId -Confirm:$false -ErrorAction Stop
                $done = $true
            } catch { $done = $false }
        }
        if (-not $done) { throw "Windows refused to restart the virtual display device $($device.InstanceId)." }
    }
    if ($ResultPath) { [IO.File]::WriteAllText($ResultPath, "count=$target", [Text.UTF8Encoding]::new($false)) }
    Write-Output "count=$target"
    if ($Action -eq 'mode') { Write-Output "mode=${Width}x${Height}" }
    exit 0} catch {
    $failure = $_.Exception
    while ($failure.InnerException) { $failure = $failure.InnerException }
    $message = $failure.Message
    if ($written) { $message = "$message The settings file was changed; restart the controlled computer if the monitor count did not apply." }
    if ($ResultPath) { [IO.File]::WriteAllText($ResultPath, $message, [Text.UTF8Encoding]::new($false)) }
    Write-Error $message -ErrorAction Continue
    exit 1
}
