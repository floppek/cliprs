<#
.SYNOPSIS
    Benchmarks `cliprs.exe` on Windows 10/11 across idle/daemon RAM, 15s/30s/60s replay
    buffering RAM, CPU overhead %, process disk write bytes/sec (verifying 0 B/s during
    buffering via Win32 GetProcessIoCounters), and async MP4 clip-save latency.

.EXAMPLE
    .\scripts\benchmark.ps1
    .\scripts\benchmark.ps1 -Windows @(15, 30, 60) -Fps 60 -Resolution 1080p -BitrateKbps 10000
#>
[CmdletBinding()]
param(
    [int[]]$Windows = @(15, 30, 60),
    [int]$Fps = 60,
    [ValidateSet("source", "1080p", "720p")]
    [string]$Resolution = "1080p",
    [int]$BitrateKbps = 10000,
    [ValidateSet("auto", "primary", "test")]
    [string]$Target = "primary",
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"

# Win32 GetProcessIoCounters helper for exact per-process disk write byte verification.
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

public static class Win32ProcessIo {
    [StructLayout(LayoutKind.Sequential)]
    public struct IO_COUNTERS {
        public ulong ReadOperationCount;
        public ulong WriteOperationCount;
        public ulong OtherOperationCount;
        public ulong ReadTransferCount;
        public ulong WriteTransferCount;
        public ulong OtherTransferCount;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool GetProcessIoCounters(IntPtr hProcess, out IO_COUNTERS lpIoCounters);
}
"@

function Get-ProcessWriteBytes {
    param([System.Diagnostics.Process]$Process)
    try {
        if ($null -eq $Process -or $Process.HasExited) {
            return [uint64]0
        }
        $counters = New-Object Win32ProcessIo+IO_COUNTERS
        if ([Win32ProcessIo]::GetProcessIoCounters($Process.Handle, [ref]$counters)) {
            return [uint64]$counters.WriteTransferCount
        }
    } catch {
        # Process exited concurrently while querying Win32 IO counters.
    }
    return [uint64]0
}

$repoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $repoRoot
try {
    if (-not $SkipBuild) {
        Write-Host "==> Building release binary (cliprs.exe)..." -ForegroundColor Cyan
        cargo build --release -p cliprs
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release -p cliprs failed"
        }
    }

    $exePath = Join-Path $repoRoot "target\release\cliprs.exe"
    if (-not (Test-Path $exePath)) {
        throw "Binary not found at $exePath"
    }
    $exeSizeMb = [Math]::Round((Get-Item $exePath).Length / 1MB, 2)
    $logicalCores = [Environment]::ProcessorCount
    Write-Host "Binary: $exePath ($exeSizeMb MB) | Logical CPUs: $logicalCores"

    # 1. Measure idle daemon baseline (paused / lightweight 5s daemon check).
    Write-Host "`n==> Measuring headless daemon baseline (5s)..." -ForegroundColor Cyan
    $tempCfg = Join-Path $env:TEMP "cliprs_bench_cfg.toml"
    if (Test-Path $tempCfg) { Remove-Item $tempCfg -Force }

    $daemonProc = Start-Process -FilePath $exePath `
        -ArgumentList @("--config", $tempCfg, "daemon", "--no-tray", "--no-hotkeys", "--max-seconds", "5") `
        -PassThru -NoNewWindow

    Start-Sleep -Milliseconds 1500
    $daemonPeakWsMb = 0.0
    $daemonPeakPrivMb = 0.0
    $daemonWriteBytes = [uint64]0
    $daemonIoStart = Get-ProcessWriteBytes $daemonProc
    $cpuStart = [TimeSpan]::Zero
    try {
        if (-not $daemonProc.HasExited) {
            $cpuStart = $daemonProc.TotalProcessorTime
        }
    } catch {}
    $wallStart = [System.Diagnostics.Stopwatch]::StartNew()

    while (-not $daemonProc.HasExited) {
        try {
            $daemonProc.Refresh()
            if ($daemonProc.HasExited) { break }
            $wsMb = $daemonProc.WorkingSet64 / 1MB
            $privMb = $daemonProc.PrivateMemorySize64 / 1MB
            if ($wsMb -gt $daemonPeakWsMb) { $daemonPeakWsMb = $wsMb }
            if ($privMb -gt $daemonPeakPrivMb) { $daemonPeakPrivMb = $privMb }

            $curDaemonWrite = Get-ProcessWriteBytes $daemonProc
            if ($curDaemonWrite -ge $daemonIoStart) {
                $daemonWriteBytes = $curDaemonWrite - $daemonIoStart
            }
        } catch {
            break
        }
        Start-Sleep -Milliseconds 250
    }
    $wallStart.Stop()
    $daemonCpuPct = 0.0
    if ($wallStart.Elapsed.TotalSeconds -gt 0) {
        try {
            $cpuDelta = ($daemonProc.TotalProcessorTime - $cpuStart).TotalSeconds
            $daemonCpuPct = ($cpuDelta / ($wallStart.Elapsed.TotalSeconds * $logicalCores)) * 100.0
        } catch {}
    }
    if (Test-Path $tempCfg) { Remove-Item $tempCfg -Force }

    Write-Host ("Daemon 5s: Peak WorkingSet = {0:N2} MB | Peak Private = {1:N2} MB | CPU = {2:N2}% | Disk Write = {3} B" -f `
        $daemonPeakWsMb, $daemonPeakPrivMb, $daemonCpuPct, $daemonWriteBytes)

    # 2. Measure replay buffering across requested window durations (15s / 30s / 60s).
    $results = @()
    foreach ($winSec in $Windows) {
        Write-Host "`n==> Benchmarking ${winSec}s replay buffer ($Resolution @ ${Fps}fps, ${BitrateKbps} kbps, target=$Target)..." -ForegroundColor Cyan
        $outMp4 = Join-Path $env:TEMP "cliprs_bench_${winSec}s.mp4"
        $stdoutLog = Join-Path $env:TEMP "cliprs_bench_${winSec}s.out.log"
        $stderrLog = Join-Path $env:TEMP "cliprs_bench_${winSec}s.err.log"
        foreach ($f in @($outMp4, $stdoutLog, $stderrLog)) {
            if (Test-Path $f) { Remove-Item $f -Force }
        }

        $args = @(
            "test-capture",
            "--seconds", "$winSec",
            "--window", "$winSec",
            "--fps", "$Fps",
            "--resolution", $Resolution,
            "--bitrate-kbps", "$BitrateKbps",
            "--target", $Target,
            "--out", $outMp4
        )

        $proc = Start-Process -FilePath $exePath -ArgumentList $args `
            -PassThru -NoNewWindow `
            -RedirectStandardOutput $stdoutLog `
            -RedirectStandardError $stderrLog

        $warmupSec = 1.5
        Start-Sleep -Milliseconds ([int]($warmupSec * 1000))
        $ioSampleStart = Get-ProcessWriteBytes $proc
        $cpuSampleStart = [TimeSpan]::Zero
        try {
            if (-not $proc.HasExited) {
                $cpuSampleStart = $proc.TotalProcessorTime
            }
        } catch {}
        $sampleWatch = [System.Diagnostics.Stopwatch]::StartNew()
        $peakWsMb = 0.0
        $peakPrivMb = 0.0
        $bufferWriteBytes = [uint64]0
        $zeroDiskWriteOk = $true

        # Sample strictly during the in-memory buffering phase (accounting for the 1.5s warmup
        # plus 1.5s safety margin before test-capture begins flushing the final MP4 to disk).
        $bufferStopSec = [Math]::Max(1.0, $winSec - $warmupSec - 1.5)
        while (-not $proc.HasExited) {
            try {
                $proc.Refresh()
                if ($proc.HasExited) { break }
                $wsMb = $proc.WorkingSet64 / 1MB
                $privMb = $proc.PrivateMemorySize64 / 1MB
                if ($wsMb -gt $peakWsMb) { $peakWsMb = $wsMb }
                if ($privMb -gt $peakPrivMb) { $peakPrivMb = $privMb }

                if ($sampleWatch.Elapsed.TotalSeconds -le $bufferStopSec) {
                    $curWrite = Get-ProcessWriteBytes $proc
                    if ($curWrite -ge $ioSampleStart) {
                        $bufferWriteBytes = $curWrite - $ioSampleStart
                    }
                    if (Test-Path $outMp4) {
                        $zeroDiskWriteOk = $false
                    }
                }
            } catch {
                break
            }
            Start-Sleep -Milliseconds 250
        }
        $sampleWatch.Stop()

        if ($proc.ExitCode -ne 0) {
            Write-Warning (Get-Content $stderrLog -Raw)
            throw "cliprs test-capture failed for ${winSec}s window (exit $($proc.ExitCode))"
        }

        $cpuPct = 0.0
        if ($sampleWatch.Elapsed.TotalSeconds -gt 0) {
            try {
                $cpuDelta = ($proc.TotalProcessorTime - $cpuSampleStart).TotalSeconds
                $cpuPct = ($cpuDelta / ($sampleWatch.Elapsed.TotalSeconds * $logicalCores)) * 100.0
            } catch {}
        }

        $outputText = Get-Content $stdoutLog -Raw
        $saveLatencyMs = "n/a"
        if ($outputText -match "Save latency\s*:\s*([0-9.]+)\s*ms") {
            $saveLatencyMs = $Matches[1]
        }
        $ringMb = "n/a"
        if ($outputText -match "Peak buffer RAM\s*:\s*[0-9]+\s*bytes\s*\(([0-9.]+)\s*MiB\)") {
            $ringMb = $Matches[1]
        }
        $fileMb = if (Test-Path $outMp4) { [Math]::Round((Get-Item $outMp4).Length / 1MB, 2) } else { 0.0 }

        $results += [PSCustomObject]@{
            WindowSec       = $winSec
            PeakWorkingSet  = "{0:N2} MB" -f $peakWsMb
            PeakPrivate     = "{0:N2} MB" -f $peakPrivMb
            RingBufferMiB   = "$ringMb MiB"
            CpuOverheadPct  = "{0:N2}%" -f $cpuPct
            BufferWriteBps  = "{0} B/s" -f [Math]::Round($bufferWriteBytes / [Math]::Max(1.0, $bufferStopSec), 1)
            ZeroFileDuring  = if ($zeroDiskWriteOk) { "PASS" } else { "FAIL" }
            SaveLatencyMs   = "$saveLatencyMs ms"
            OutputMp4MB     = "$fileMb MB"
        }

        foreach ($f in @($outMp4, $stdoutLog, $stderrLog)) {
            if (Test-Path $f) { Remove-Item $f -Force }
        }
    }

    Write-Host "`n=== cliprs Windows Benchmark Results ===" -ForegroundColor Green
    $results | Format-Table -AutoSize
} finally {
    Pop-Location
}
