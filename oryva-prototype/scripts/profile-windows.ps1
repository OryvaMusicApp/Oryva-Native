# Sample one running Oryva process. No window titles, URLs or profile paths.
param(
    [Parameter(Mandatory)][int]$ProcessId,
    [ValidateRange(5, 600)][int]$Seconds = 30
)
$ErrorActionPreference = 'Stop'
$app = Get-Process -Id $ProcessId
if ($app.ProcessName -ne 'oryva-native') { throw 'Expected oryva-native.exe' }
$clock = [Diagnostics.Stopwatch]::StartNew()
$previous = $app.TotalProcessorTime.TotalSeconds
$last = 0.0
$gpuAvailable = $true
$samples = while ($clock.Elapsed.TotalSeconds -lt $Seconds) {
    Start-Sleep -Milliseconds 1000
    $gpu = $null
    if ($gpuAvailable) {
        try {
            # Use the busiest engine, like Task Manager. Some VMs have no counters.
            $engines = Get-CimInstance Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine `
                -Filter "Name LIKE 'pid[_]${ProcessId}[_]%'" -ErrorAction Stop
            $gpu = ($engines | Measure-Object -Property UtilizationPercentage -Maximum).Maximum
        } catch { $gpuAvailable = $false }
    }
    $app.Refresh()
    if ($app.HasExited) { break }
    $now = $clock.Elapsed.TotalSeconds
    $cpu = $app.TotalProcessorTime.TotalSeconds
    [pscustomobject]@{
        CPU_percent = 100 * ($cpu - $previous) / ($now - $last) / [Environment]::ProcessorCount
        WorkingSet_MiB = $app.WorkingSet64 / 1MB
        PrivateCommit_MiB = $app.PrivateMemorySize64 / 1MB
        GPU_percent = $gpu
    }
    $previous = $cpu
    $last = $now
}
if (!$samples) { throw 'Process exited before sampling' }
foreach ($key in 'CPU_percent','WorkingSet_MiB','PrivateCommit_MiB','GPU_percent') {
    $stats = $samples | Where-Object { $null -ne $_.$key } | Measure-Object -Property $key -Average -Maximum
    if ($stats.Count) {
        '{0} avg={1:N2} peak={2:N2} samples={3}' -f $key,$stats.Average,$stats.Maximum,$stats.Count
    } else { "$key unavailable" }
}
