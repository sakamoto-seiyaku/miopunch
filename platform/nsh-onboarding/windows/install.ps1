# Developer registration of the Windows share and Explorer entry points.
[CmdletBinding()]
param([Parameter(Mandatory = $true)][string]$InstallDirectory)

$ErrorActionPreference = 'Stop'
$directory = (Resolve-Path -LiteralPath $InstallDirectory).ProviderPath
if ([Environment]::OSVersion.Version -lt [Version]'10.0.19041.0') {
    throw 'MioCube sharing requires Windows 10 build 19041 or later.'
}
foreach ($name in 'MioCube-Onboarding.exe', 'miocube_share_shell.dll') {
    if (!(Test-Path -LiteralPath (Join-Path $directory $name) -PathType Leaf)) {
        throw "Missing Windows build artifact: $name"
    }
}
$development = Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock' -ErrorAction SilentlyContinue
if (!$development -or $development.AllowDevelopmentWithoutDevLicense -ne 1) {
    throw 'Unsigned developer registration requires Developer Mode to be already enabled.'
}

$manifest = Join-Path $directory 'AppxManifest.xml'
if ([IO.Path]::GetFullPath($PSScriptRoot) -ne [IO.Path]::GetFullPath($directory)) {
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'AppxManifest.xml') -Destination $manifest -Force
    [void](New-Item -ItemType Directory -Path (Join-Path $directory 'Assets') -Force)
    foreach ($name in 'StoreLogo.png', 'Square44x44Logo.png', 'Square150x150Logo.png') {
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot "Assets\$name") -Destination (Join-Path $directory "Assets\$name") -Force
    }
}
Add-AppxPackage -Register $manifest -ExternalLocation $directory
$package = Get-AppxPackage -Name 'MioCube.Desktop'
if (!$package) { throw 'MioCube identity registration did not produce an installed package.' }
# Classic Explorer menus use the same COM command and real IShellItemArray as
# the packaged Windows 11 menu. No paths are expanded into a command line.
$class = 'HKCU:\Software\Classes\CLSID\{D2C58F67-6B8F-4A36-B346-8D05B9152D70}'
$inproc = Join-Path $class 'InprocServer32'
[void](New-Item -Path $inproc -Force)
Set-Item -LiteralPath $inproc -Value (Join-Path $directory 'miocube_share_shell.dll')
[void](New-ItemProperty -LiteralPath $inproc -Name 'ThreadingModel' -Value 'Apartment' -PropertyType String -Force)
$verb = 'HKCU:\Software\Classes\AllFilesystemObjects\shell\MioCube.SendFiles'
[void](New-Item -Path $verb -Force)
[void](New-ItemProperty -LiteralPath $verb -Name 'MUIVerb' -Value '发送到 MioCube' -PropertyType String -Force)
[void](New-ItemProperty -LiteralPath $verb -Name 'ExplorerCommandHandler' -Value '{D2C58F67-6B8F-4A36-B346-8D05B9152D70}' -PropertyType String -Force)
[void](New-ItemProperty -LiteralPath $verb -Name 'MultiSelectModel' -Value 'Player' -PropertyType String -Force)
if (!('MioCube.ShellRegistration' -as [type])) {
    Add-Type -Namespace MioCube -Name ShellRegistration -MemberDefinition '[System.Runtime.InteropServices.DllImport("shell32.dll")] public static extern void SHChangeNotify(uint change, uint flags, System.IntPtr item1, System.IntPtr item2);'
}
[MioCube.ShellRegistration]::SHChangeNotify(0x08000000, 0, [IntPtr]::Zero, [IntPtr]::Zero)
[PSCustomObject]@{
    PackageFullName = $package.PackageFullName
    AppUserModelId = $package.PackageFamilyName + '!MioCube'
    ExternalLocation = $directory
}
