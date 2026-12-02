[CmdletBinding(DefaultParameterSetName = 'Interactive')]
param(
    [Parameter(Mandatory = $true, ParameterSetName = 'Interactive')]
    [string] $Log,
    [Parameter(Mandatory = $true, ParameterSetName = 'Compile')]
    [switch] $CompileOnly
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName WindowsBase, PresentationCore, PresentationFramework, System.Xaml
Add-Type -Path (Join-Path $PSScriptRoot 'windows_stream_fixture.cs') -ReferencedAssemblies @(
    [Windows.Window].Assembly.Location,
    [Windows.Media.Visual].Assembly.Location,
    [Windows.Threading.Dispatcher].Assembly.Location,
    [System.Xaml.XamlReader].Assembly.Location
)
if (!$CompileOnly) {
    [MioCube.StreamFixture]::Run($Log)
}
