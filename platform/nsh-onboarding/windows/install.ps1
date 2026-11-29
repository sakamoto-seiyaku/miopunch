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
[PSCustomObject]@{
    PackageFullName = $package.PackageFullName
    AppUserModelId = $package.PackageFamilyName + '!MioCube'
    ExternalLocation = $directory
}
