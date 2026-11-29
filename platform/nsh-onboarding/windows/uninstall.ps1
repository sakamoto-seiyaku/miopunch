# Remove this user's integration identity; retain the app and node data.
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Get-AppxPackage -Name 'MioCube.Desktop' | Remove-AppxPackage
