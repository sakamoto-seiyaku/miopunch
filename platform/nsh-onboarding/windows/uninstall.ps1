# Remove this user's integration identity; retain the app and node data.
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$verb = 'HKCU:\Software\Classes\AllFilesystemObjects\shell\MioCube.SendFiles'
if (Test-Path -LiteralPath $verb) { Remove-Item -LiteralPath $verb -Recurse }
$class = 'HKCU:\Software\Classes\CLSID\{D2C58F67-6B8F-4A36-B346-8D05B9152D70}'
if (Test-Path -LiteralPath $class) { Remove-Item -LiteralPath $class -Recurse }
if (!('MioCube.ShellRegistration' -as [type])) {
    Add-Type -Namespace MioCube -Name ShellRegistration -MemberDefinition '[System.Runtime.InteropServices.DllImport("shell32.dll")] public static extern void SHChangeNotify(uint change, uint flags, System.IntPtr item1, System.IntPtr item2);'
}
[MioCube.ShellRegistration]::SHChangeNotify(0x08000000, 0, [IntPtr]::Zero, [IntPtr]::Zero)
Get-AppxPackage -Name 'MioCube.Desktop' | Remove-AppxPackage
