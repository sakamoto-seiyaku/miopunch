param(
    [Parameter(Mandatory = $true)]
    [ValidateRange(1, 2147483647)]
    [int] $ProcessId,
    [Parameter(Mandatory = $true)]
    [string] $Log
)

$ErrorActionPreference = 'Stop'
$target = Get-Process -Id $ProcessId
if ($target.Name -ne 'miopunch-windows-stream') {
    throw 'Select the PID of the current miopunch-windows-stream process.'
}
$file = [IO.File]::Open($Log, 'CreateNew', 'Write', 'Read')
$out = [IO.StreamWriter]::new($file)
$out.AutoFlush = $true
try {
    $started = $target.StartTime
    $logicalCpus = [Environment]::ProcessorCount
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $previousWall = $clock.Elapsed.TotalMilliseconds
    $previousCpu = $target.TotalProcessorTime.TotalMilliseconds
    $filter = "Name LIKE 'pid[_]${ProcessId}[_]%'"

    while ($true) {
        Start-Sleep -Seconds 1
        $target.Refresh()
        if ($target.HasExited -or $target.StartTime -ne $started) { break }
        $wall = $clock.Elapsed.TotalMilliseconds
        $cpu = $target.TotalProcessorTime.TotalMilliseconds
        $sample = [ordered]@{
            sample_ms = [long] $wall
            cpu_cores_used = ($cpu - $previousCpu) / ($wall - $previousWall)
            logical_cpus = $logicalCpus
            gpu_engines = @()
        }
        try {
            # Engine percentages do not form an additive total across
            # independent engines or adapters.
            $sample.gpu_engines = @(
                Get-CimInstance -ClassName Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine -Filter $filter -Property Name, UtilizationPercentage |
                    ForEach-Object {
                        [ordered]@{ instance = $_.Name; percent = $_.UtilizationPercentage }
                    }
            )
        } catch {
            $sample.gpu_counter_error = $_.Exception.Message
        }
        $out.WriteLine(($sample | ConvertTo-Json -Depth 4 -Compress))
        $previousCpu = $cpu
        $previousWall = $wall
    }
} finally {
    $out.Dispose()
    $file.Dispose()
}
