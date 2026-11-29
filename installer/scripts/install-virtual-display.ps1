<# Pinned signed VirtualDrivers 25.7.23; register the ROOT device as well as its INF. #>
[CmdletBinding()]
param([string]$SourceZip, [string]$DriverRoot, [string]$ResultPath)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ownedTemp = $null
$installMutex = $null
$ownsInstall = $false
try {
    if (-not [Environment]::Is64BitProcess) { throw '64-bit Windows PowerShell is required.' }
    $principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Administrator permission is required on the computer receiving the driver.' }
    # Keep ownership in the elevated installer, so a timed-out GUI cannot start
    # a second driver update while the first installer is still running.
    $security = [Security.AccessControl.MutexSecurity]::new()
    foreach ($sid in @('S-1-5-18','S-1-5-32-544')) {
        $identity = [Security.Principal.SecurityIdentifier]::new($sid)
        $security.AddAccessRule([Security.AccessControl.MutexAccessRule]::new($identity,[Security.AccessControl.MutexRights]::FullControl,[Security.AccessControl.AccessControlType]::Allow))
    }
    $created = $false
    $installMutex = [Threading.Mutex]::new($false,'Global\TSRemote-VirtualDisplayInstall',[ref]$created,$security)
    try { $ownsInstall = $installMutex.WaitOne(0) } catch [Threading.AbandonedMutexException] { $ownsInstall = $true }
    if (-not $ownsInstall) { throw 'Another virtual display installation is still running on this computer. Wait for it to finish before retrying.' }
    $ownedTemp = Join-Path ([IO.Path]::GetTempPath()) ('TSRemote-VDD-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $ownedTemp | Out-Null
    if ([string]::IsNullOrWhiteSpace($SourceZip)) {
        $SourceZip = Join-Path $ownedTemp 'driver.zip'
        Invoke-WebRequest -UseBasicParsing -Uri 'https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/25.7.23/VirtualDisplayDriver-x86.Driver.Only.zip' -OutFile $SourceZip
    }
    if ((Get-FileHash -Algorithm SHA256 -LiteralPath $SourceZip).Hash -ne 'E24210692B442B39AF763536330CE78B423F19342B7A7792C26DE3944E418B3A') { throw 'Driver package SHA-256 verification failed.' }
    # Never remove a caller-supplied directory; only extract inside our unique directory.
    $extract = Join-Path $ownedTemp 'driver'
    Expand-Archive -LiteralPath $SourceZip -DestinationPath $extract
    $inf = Join-Path $extract 'VirtualDisplayDriver\MttVDD.inf'
    $cat = Join-Path $extract 'VirtualDisplayDriver\mttvdd.cat'
    $signature = Get-AuthenticodeSignature -LiteralPath $cat
    if ($signature.Status -ne 'Valid' -or -not $signature.SignerCertificate) { throw 'Windows cannot validate the driver catalog signature; no device was created.' }
    # A valid Authenticode chain is distinct from publisher trust. Session 0
    # cannot show the Windows publisher prompt and otherwise fails E0000242.
    # Trust only this pinned package's validated signing leaf, never a root CA.
    $publisher = [Security.Cryptography.X509Certificates.X509Store]::new('TrustedPublisher','LocalMachine')
    try {
        $publisher.Open([Security.Cryptography.X509Certificates.OpenFlags]::ReadWrite)
        if (-not ($publisher.Certificates | Where-Object { $_.Thumbprint -eq $signature.SignerCertificate.Thumbprint })) {
            $publisher.Add($signature.SignerCertificate)
        }
    } finally { $publisher.Close() }
    # VDD reads VDDPATH, not the INF extraction directory. Preserve existing settings.
    $key = 'HKLM:\SOFTWARE\MikeTheTech\VirtualDisplayDriver'
    $existing = Get-ItemProperty -LiteralPath $key -Name VDDPATH -ErrorAction SilentlyContinue
    $settingsDir = if ($existing -and $existing.VDDPATH) { [string]$existing.VDDPATH } else {
        $legacy = Join-Path $env:SystemDrive 'VirtualDisplayDriver'
        if (Test-Path -LiteralPath (Join-Path $legacy 'vdd_settings.xml')) { $legacy } else { Join-Path $env:ProgramData 'TSRemote\VirtualDisplayDriver' }
    }
    New-Item -ItemType Directory -Path $settingsDir -Force | Out-Null
    $settings = Join-Path $settingsDir 'vdd_settings.xml'
    if (-not (Test-Path -LiteralPath $settings)) {
        $sizes = @(@(800,600),@(1280,720),@(1280,800),@(1366,768),@(1600,900),@(1920,1080),@(1920,1200),@(2560,1440),@(2560,1600),@(2880,1800),@(3200,1800),@(3840,2160),@(3840,2400))
        $modes = ($sizes | ForEach-Object { '<resolution><width>'+$_[0]+'</width><height>'+$_[1]+'</height><refresh_rate>60</refresh_rate></resolution>' }) -join ''
        $xml = '<?xml version="1.0" encoding="utf-8"?><vdd_settings><monitors><count>1</count></monitors><gpu><friendlyname>default</friendlyname></gpu><global><g_refresh_rate>30</g_refresh_rate><g_refresh_rate>60</g_refresh_rate><g_refresh_rate>90</g_refresh_rate><g_refresh_rate>120</g_refresh_rate><g_refresh_rate>144</g_refresh_rate></global><resolutions>'+$modes+'</resolutions><options><CustomEdid>false</CustomEdid><HardwareCursor>true</HardwareCursor><SDR10bit>false</SDR10bit><HDRPlus>false</HDRPlus><logging>false</logging><debuglogging>false</debuglogging></options></vdd_settings>'
        [IO.File]::WriteAllText($settings, $xml, [Text.UTF8Encoding]::new($false))
    }
    New-Item -Path $key -Force | Out-Null
    New-ItemProperty -LiteralPath $key -Name VDDPATH -Value $settingsDir -PropertyType String -Force | Out-Null
    # pnputil /add-driver does not create a root-enumerated device. Use SetupAPI,
    # equivalent to the upstream nefcon install command, without an extra installer.
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
public static class TSRemoteVddSetup {
 [StructLayout(LayoutKind.Sequential)] public struct Device { public uint cbSize; public Guid ClassGuid; public uint DevInst; public IntPtr Reserved; }
 [DllImport("setupapi.dll",SetLastError=true)] static extern IntPtr SetupDiCreateDeviceInfoList(ref Guid g,IntPtr parent);
 [DllImport("setupapi.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern bool SetupDiCreateDeviceInfoW(IntPtr list,string name,ref Guid g,string description,IntPtr parent,uint flags,ref Device data);
 [DllImport("setupapi.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern bool SetupDiSetDeviceRegistryPropertyW(IntPtr list,ref Device data,uint property,byte[] value,uint size);
 [DllImport("setupapi.dll",SetLastError=true)] static extern bool SetupDiCallClassInstaller(uint function,IntPtr list,ref Device data);
 [DllImport("setupapi.dll",SetLastError=true)] static extern bool SetupDiDestroyDeviceInfoList(IntPtr list);
 [DllImport("newdev.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern bool UpdateDriverForPlugAndPlayDevicesW(IntPtr parent,string hardwareId,string inf,uint flags,out bool reboot);
 static void Check(bool ok,string stage) { CheckError(ok,stage,Marshal.GetLastWin32Error()); }
 static void CheckError(bool ok,string stage,int code) {
  if(!ok) { string detail=new Win32Exception(code).Message;
   if(unchecked((uint)code)==0xe0000242) detail="Windows does not trust this driver publisher. Check LocalMachine TrustedPublisher policy on the controlled computer.";
   throw new InvalidOperationException(stage+": "+detail+" (0x"+unchecked((uint)code).ToString("X8")+"). See C:\\Windows\\INF\\setupapi.dev.log.");
  }
 }
 public static bool CompleteUpdate(bool updated,bool create,int error,bool reboot) {
  // ERROR_NO_MORE_ITEMS means no better driver was found. This is success
  // only for a device that was already registered before this request.
  if(!updated && !create && error==259) return false;
  CheckError(updated,"Install virtual display driver",error);
  return reboot;
 }
 public static bool Install(string inf,bool create) {
  Guid g=new Guid("4d36e968-e325-11ce-bfc1-08002be10318");
  IntPtr list=SetupDiCreateDeviceInfoList(ref g,IntPtr.Zero);
  Check(list!=new IntPtr(-1),"Create device list");
  Device d=new Device(); d.cbSize=(uint)Marshal.SizeOf(typeof(Device)); bool registered=false;
  try {
   if(create) {
    Check(SetupDiCreateDeviceInfoW(list,"MttVDD",ref g,"TS Remote Virtual Display",IntPtr.Zero,1,ref d),"Create virtual adapter");
    byte[] id=System.Text.Encoding.Unicode.GetBytes("Root\\MttVDD\0\0");
    Check(SetupDiSetDeviceRegistryPropertyW(list,ref d,1,id,(uint)id.Length),"Set hardware ID");
    Check(SetupDiCallClassInstaller(0x19,list,ref d),"Register virtual adapter"); registered=true;
   }
   // INSTALLFLAG_NONINTERACTIVE, without INSTALLFLAG_FORCE. Reinstalling an
   // already current active adapter unnecessarily can require a device restart.
   bool reboot; bool updated=UpdateDriverForPlugAndPlayDevicesW(IntPtr.Zero,"Root\\MttVDD",inf,4,out reboot);
   int error=Marshal.GetLastWin32Error();
   return CompleteUpdate(updated,create,error,reboot);
  } catch { if(registered) SetupDiCallClassInstaller(5,list,ref d); throw; }
  finally { SetupDiDestroyDeviceInfoList(list); }
 }
}
'@
    # Existing installs may have ROOT\DISPLAY instance names. Match their
    # hardware ID, not the generated instance path, to avoid duplicate devices.
    $present = @(Get-CimInstance Win32_PnPEntity -Filter "PNPClass='Display'" | Where-Object { $_.HardwareID -contains 'Root\MttVDD' })
    $reboot = [TSRemoteVddSetup]::Install($inf, $present.Count -eq 0)
    foreach ($oldDevice in $present) {
        & "$env:WINDIR\System32\pnputil.exe" /enable-device $oldDevice.PNPDeviceID | Out-Null
    }
    & "$env:WINDIR\System32\pnputil.exe" /scan-devices | Out-Null
    $device = $null
    for ($attempt = 0; $attempt -lt 20; $attempt++) {
        $device = Get-CimInstance Win32_PnPEntity -Filter "PNPClass='Display'" | Where-Object { $_.HardwareID -contains 'Root\MttVDD' -and $_.ConfigManagerErrorCode -eq 0 } | Select-Object -First 1
        if ($device) { break }
        Start-Sleep -Milliseconds 500
    }
    if (-not $device -and -not $reboot) { throw 'Driver staged but the virtual display device did not start. Check Device Manager; a reboot may be required.' }
    $message = if ($reboot) { 'Virtual display driver installed; Windows requires a reboot before it can be used.' } else { 'Virtual display device is installed and running. Refresh the remote screen list to select it.' }
    if ($ResultPath) { [IO.File]::WriteAllText($ResultPath,$message,[Text.UTF8Encoding]::new($false)) }
    Write-Output $message
    exit 0
} catch {
    $failure = $_.Exception
    while ($failure.InnerException) { $failure = $failure.InnerException }
    $message = $failure.Message
    if ($ResultPath) { [IO.File]::WriteAllText($ResultPath,$message,[Text.UTF8Encoding]::new($false)) }
    Write-Error $message -ErrorAction Continue
    exit 1
} finally {
    if ($ownedTemp -and (Test-Path -LiteralPath $ownedTemp)) { Remove-Item -LiteralPath $ownedTemp -Recurse -Force -ErrorAction SilentlyContinue }
    if ($ownsInstall) { $installMutex.ReleaseMutex() }
    if ($installMutex) { $installMutex.Dispose() }
}
