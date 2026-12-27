# Compare local builds using generated video and synthetic audio only.
param(
    [Parameter(Mandatory)][string[]]$Executables,
    [ValidateRange(5, 600)][int]$Seconds = 15
)
$ErrorActionPreference = 'Stop'
$work = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ("cliprs-bench-" + [guid]::NewGuid()))
$config = Join-Path $work.FullName 'bench.toml'
@'
output_dir = "bench-clips"
[capture]
target = { kind = "test_pattern" }
resolution = { preset = "custom", width = 320, height = 180 }
fps = 30
[buffer]
duration_secs = 5
[encoder]
preference = "software"
bitrate_kbps = 2000
'@ | Set-Content -LiteralPath $config -Encoding ascii
foreach ($file in $Executables) {
    $exe = Get-Item -LiteralPath $file
    $limit = $Seconds + 8
    $process = Start-Process -FilePath $exe.FullName -WorkingDirectory $work.FullName -WindowStyle Hidden -PassThru -ArgumentList "--config bench.toml daemon --no-tray --no-hotkeys --max-seconds $limit"
    Start-Sleep -Seconds 6
    $process.Refresh()
    if ($process.HasExited) { throw "Early exit from $file (code $($process.ExitCode))" }
    $initial = $process.TotalProcessorTime.TotalSeconds
    $timer = [Diagnostics.Stopwatch]::StartNew()
    $memory = for ($i = 0; $i -lt $Seconds; $i++) {
        Start-Sleep -Seconds 1
        $process.Refresh()
        if ($process.HasExited) { throw "Incomplete sample for $file" }
        $process.PrivateMemorySize64 / 1MB
    }
    $cpuSeconds = $process.TotalProcessorTime.TotalSeconds - $initial
    $percent = 100 * $cpuSeconds / $timer.Elapsed.TotalSeconds / [Environment]::ProcessorCount
    if (!$process.WaitForExit(15000) -or $process.ExitCode -ne 0) { throw "Daemon failed to finish for $file" }
    [pscustomobject]@{
        Version = $exe.VersionInfo.ProductVersion
        CpuPercent = [math]::Round($percent, 3)
        MeanPrivateMiB = [math]::Round(($memory | Measure-Object -Average).Average, 2)
        PeakPrivateMiB = [math]::Round(($memory | Measure-Object -Maximum).Maximum, 2)
    }
}
