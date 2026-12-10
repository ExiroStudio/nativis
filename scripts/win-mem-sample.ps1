<#
.SYNOPSIS
    Samples Nativis process memory (Working Set, Private Bytes, and Windows GPU Process Memory) to CSV.
.DESCRIPTION
    Zero-dependency PowerShell script for Windows 10/11.
    Samples every IntervalSeconds (default: 5) and writes a CSV report.
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\scripts\win-mem-sample.ps1 -OutFile baseline.csv -DurationSeconds 60
#>
param(
    [string]$ProcessName = "nativis",
    [int]$IntervalSeconds = 5,
    [int]$DurationSeconds = 0,
    [string]$OutFile = "nativis-mem-sample.csv",
    [string]$DownscaleMode = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Continue"

if ([string]::IsNullOrWhiteSpace($DownscaleMode)) {
    if (-not [string]::IsNullOrWhiteSpace($env:NATIVIS_VIDEO_DOWNSCALE)) {
        $DownscaleMode = $env:NATIVIS_VIDEO_DOWNSCALE
    } else {
        $DownscaleMode = "unset"
    }
}

$header = "timestamp_utc,downscale_mode,pid,process_name,working_set_bytes,private_bytes,gpu_dedicated_bytes,gpu_shared_bytes,working_set_mb,private_mb,gpu_dedicated_mb,gpu_shared_mb"
Set-Content -Path $OutFile -Value $header -Encoding UTF8

function Get-GpuProcessMemoryBytes {
    param([int]$TargetPid)
    $dedicated = $null
    $shared = $null
    $pattern = "pid_${TargetPid}_*"

    try {
        $dedSamples = Get-Counter -Counter "\GPU Process Memory($pattern)\Dedicated Usage" -ErrorAction Stop
        $sum = 0.0
        foreach ($s in $dedSamples.CounterSamples) {
            $sum += [double]$s.CookedValue
        }
        $dedicated = [int64]$sum
    } catch {
        $dedicated = $null
    }

    try {
        $shrSamples = Get-Counter -Counter "\GPU Process Memory($pattern)\Shared Usage" -ErrorAction Stop
        $sum = 0.0
        foreach ($s in $shrSamples.CounterSamples) {
            $sum += [double]$s.CookedValue
        }
        $shared = [int64]$sum
    } catch {
        $shared = $null
    }

    return @{
        Dedicated = $dedicated
        Shared    = $shared
    }
}

function Format-MB {
    param($Bytes)
    if ($null -eq $Bytes) { return "" }
    return [math]::Round(([double]$Bytes / 1MB), 2).ToString([System.Globalization.CultureInfo]::InvariantCulture)
}

Write-Host "Sampling '$ProcessName' (mode=$DownscaleMode) every ${IntervalSeconds}s -> $OutFile (DurationSeconds=$DurationSeconds, 0=until Ctrl+C)"
$startTime = Get-Date

while ($true) {
    $now = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
    $procs = @(Get-Process -Name $ProcessName -ErrorAction SilentlyContinue)

    if ($procs.Count -eq 0) {
        Write-Host "[$now] Process '$ProcessName' not found; waiting..."
    } else {
        foreach ($p in $procs) {
            $ws = [int64]$p.WorkingSet64
            $priv = [int64]$p.PrivateMemorySize64
            $gpu = Get-GpuProcessMemoryBytes -TargetPid $p.Id

            $dedVal = if ($null -ne $gpu.Dedicated) { $gpu.Dedicated.ToString() } else { "" }
            $shrVal = if ($null -ne $gpu.Shared) { $gpu.Shared.ToString() } else { "" }

            $wsMb = Format-MB $ws
            $privMb = Format-MB $priv
            $dedMb = Format-MB $gpu.Dedicated
            $shrMb = Format-MB $gpu.Shared

            $row = "$now,$DownscaleMode,$($p.Id),$($p.ProcessName),$ws,$priv,$dedVal,$shrVal,$wsMb,$privMb,$dedMb,$shrMb"
            Add-Content -Path $OutFile -Value $row -Encoding UTF8

            Write-Host ("[{0}] mode={1} PID={2} WS={3} MB Private={4} MB GPU_Ded={5} MB GPU_Shr={6} MB" -f `
                $now, $DownscaleMode, $p.Id, $wsMb, $privMb, $(if ($dedMb) { $dedMb } else { "N/A" }), $(if ($shrMb) { $shrMb } else { "N/A" }))
        }
    }

    if ($DurationSeconds -gt 0) {
        $elapsed = ((Get-Date) - $startTime).TotalSeconds
        if ($elapsed -ge $DurationSeconds) {
            break
        }
    }

    Start-Sleep -Seconds $IntervalSeconds
}

Write-Host "Done. Saved CSV to $OutFile"
