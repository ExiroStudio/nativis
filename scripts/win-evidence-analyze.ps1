<#
.SYNOPSIS
    Analyzes a Nativis Windows evidence folder produced by win-evidence.ps1.
.DESCRIPTION
    Windows PowerShell 5.1 compatible (no PS7 syntax, pure ASCII).
    Joins in-process trace-frames.csv with external sampler.csv via UTC-ms interpolation,
    writes per-run analyzed-frames.csv, computes per-mode steady-state statistics,
    cross-checks internal vs external OS/GPU numbers, flags VM/decode validity issues,
    and writes summary.md + mode-summary.csv.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$EvidenceDir,
    [double]$WarmupSec = 10.0,
    [double]$CrossCheckWarnPct = 15.0,
    [string]$OutDir = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if (-not (Test-Path -LiteralPath $EvidenceDir)) {
    throw "EvidenceDir not found: $EvidenceDir"
}
$EvidenceDir = (Resolve-Path -LiteralPath $EvidenceDir).Path
if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = $EvidenceDir
}
if (-not (Test-Path -LiteralPath $OutDir)) {
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
}
$OutDir = (Resolve-Path -LiteralPath $OutDir).Path

function Try-ParseDouble([string]$s, [ref]$outVal) {
    if ([string]::IsNullOrWhiteSpace($s)) { return $false }
    $v = 0.0
    $ok = [double]::TryParse($s, [System.Globalization.NumberStyles]::Float, [System.Globalization.CultureInfo]::InvariantCulture, [ref]$v)
    if ($ok) { $outVal.Value = $v }
    return $ok
}

function Try-ParseInt64([string]$s, [ref]$outVal) {
    if ([string]::IsNullOrWhiteSpace($s)) { return $false }
    $v = 0L
    $ok = [long]::TryParse($s, [System.Globalization.NumberStyles]::Integer, [System.Globalization.CultureInfo]::InvariantCulture, [ref]$v)
    if ($ok) { $outVal.Value = $v }
    return $ok
}

function Get-Percentile([double[]]$Values, [double]$Pct) {
    if ($null -eq $Values -or $Values.Count -eq 0) { return $null }
    $sorted = @($Values | Sort-Object)
    if ($sorted.Count -eq 1) { return $sorted[0] }
    $rank = ($Pct / 100.0) * ($sorted.Count - 1)
    $lo = [int][Math]::Floor($rank)
    $hi = [int][Math]::Ceiling($rank)
    if ($lo -eq $hi) { return $sorted[$lo] }
    $frac = $rank - $lo
    return $sorted[$lo] + ($sorted[$hi] - $sorted[$lo]) * $frac
}

function Format-MedianMinMax([double[]]$Values, [string]$Fmt) {
    if ($null -eq $Values -or $Values.Count -eq 0) { return "N/A" }
    $sorted = @($Values | Sort-Object)
    $med = Get-Percentile $sorted 50.0
    $min = $sorted[0]
    $max = $sorted[$sorted.Count - 1]
    $inv = [System.Globalization.CultureInfo]::InvariantCulture
    return ("{0} [{1}-{2}]" -f $med.ToString($Fmt, $inv), $min.ToString($Fmt, $inv), $max.ToString($Fmt, $inv))
}

function Interpolate-Series([object[]]$Samples, [double]$TargetUtcMs, [string]$PropName) {
    if ($null -eq $Samples -or $Samples.Count -eq 0) { return $null }
    $valid = New-Object System.Collections.Generic.List[object]
    foreach ($s in $Samples) {
        $prop = $s.PSObject.Properties[$PropName]
        if ($null -eq $prop) { continue }
        $v = 0.0
        if (Try-ParseDouble ([string]$prop.Value) ([ref]$v)) {
            $valid.Add([PSCustomObject]@{ t = [double]$s.utc_ms_num; v = $v })
        }
    }
    if ($valid.Count -eq 0) { return $null }
    if ($valid.Count -eq 1) {
        if ([Math]::Abs($TargetUtcMs - $valid[0].t) -le 5000.0) { return $valid[0].v }
        return $null
    }
    if ($TargetUtcMs -le $valid[0].t) {
        if (($valid[0].t - $TargetUtcMs) -le 2000.0) { return $valid[0].v }
        return $null
    }
    $last = $valid[$valid.Count - 1]
    if ($TargetUtcMs -ge $last.t) {
        if (($TargetUtcMs - $last.t) -le 2000.0) { return $last.v }
        return $null
    }
    # Binary search / scan for bracketing samples
    $lo = 0
    $hi = $valid.Count - 1
    while (($hi - $lo) -gt 1) {
        $mid = [int](($lo + $hi) / 2)
        if ($valid[$mid].t -le $TargetUtcMs) { $lo = $mid } else { $hi = $mid }
    }
    $a = $valid[$lo]
    $b = $valid[$hi]
    $dt = $b.t - $a.t
    if ($dt -le 0.0) { return $a.v }
    $alpha = ($TargetUtcMs - $a.t) / $dt
    return $a.v + ($b.v - $a.v) * $alpha
}

# --- Read env.json & verdict ---
$envPath = Join-Path $EvidenceDir "env.json"
$envData = $null
if (Test-Path -LiteralPath $envPath) {
    $envData = Get-Content -LiteralPath $envPath -Raw | ConvertFrom-Json
}

$virtualAdapter = $false
$gpuCounterAvail = $false
$d3d11HwLikely = $false
$osCaption = "unknown"
$adapterSummary = "unknown"
if ($null -ne $envData) {
    if ($null -ne $envData.verdict) {
        $virtualAdapter = [bool]$envData.verdict.virtual_adapter_detected
        $gpuCounterAvail = [bool]$envData.verdict.gpu_process_memory_counter_available
        $d3d11HwLikely = [bool]$envData.verdict.d3d11va_hardware_available_likely
    }
    if ($null -ne $envData.os) {
        $osCaption = ("{0} (Build {1})" -f $envData.os.caption, $envData.os.build_number)
    }
    if ($null -ne $envData.adapters) {
        $adapterNames = @($envData.adapters | ForEach-Object { "{0} (drv {1})" -f $_.Name, $_.DriverVersion })
        if ($adapterNames.Count -gt 0) { $adapterSummary = $adapterNames -join "; " }
    }
}

# --- Discover runs ---
$runDirs = @(Get-ChildItem -LiteralPath $EvidenceDir -Directory | Where-Object { $_.Name -like "run-*" } | Sort-Object Name)
$perRunSummaries = New-Object System.Collections.Generic.List[object]
$skippedRuns = New-Object System.Collections.Generic.List[string]

foreach ($rd in $runDirs) {
    $tracePath = Join-Path $rd.FullName "trace-frames.csv"
    $samplerPath = Join-Path $rd.FullName "sampler.csv"
    $metaPath = Join-Path $rd.FullName "run-meta.json"
    $outAnalyzedPath = Join-Path $rd.FullName "analyzed-frames.csv"

    $meta = $null
    if (Test-Path -LiteralPath $metaPath) {
        $meta = Get-Content -LiteralPath $metaPath -Raw | ConvertFrom-Json
    }

    $launchInvalid = ""
    if ($null -ne $meta -and $null -ne $meta.PSObject.Properties["invalid_reason"]) {
        $launchInvalid = [string]$meta.invalid_reason
    }

    if (-not (Test-Path -LiteralPath $tracePath)) {
        $skippedRuns.Add(("{0}: NO DATA (no trace-frames.csv){1}" -f $rd.Name, $(if ($launchInvalid) { ", reason=$launchInvalid" } else { "" })))
        continue
    }

    $modeKey = $rd.Name
    $downscaleMode = "unknown"
    $zeroCopyMode = "unknown"
    $gpuPref = "unknown"
    $clipName = "unknown"
    $baselineMeta = $null
    if ($null -ne $meta) {
        $clipName = [string]$meta.clip_name
        if ($null -ne $meta.env) {
            $downscaleMode = [string]$meta.env.NATIVIS_VIDEO_DOWNSCALE
            $zeroCopyMode = [string]$meta.env.NATIVIS_D3D11_ZERO_COPY
            $gpuPref = [string]$meta.env.NATIVIS_D3D11_GPU_PREFERENCE
        }
        $modeKey = ("{0}|ds={1}|zc={2}|gp={3}" -f $clipName, $downscaleMode, $zeroCopyMode, $gpuPref)
        if ($null -ne $meta.PSObject.Properties["baseline_after_open_private_bytes"] -and $null -ne $meta.baseline_after_open_private_bytes) {
            $bTmp = 0.0
            if (Try-ParseDouble ([string]$meta.baseline_after_open_private_bytes) ([ref]$bTmp)) {
                $baselineMeta = $bTmp
            }
        }
    }

    # Parse trace-frames.csv metadata comments + CSV rows
    $lines = @(Get-Content -LiteralPath $tracePath)
    $anchorUtcMs = 0.0
    $anchorTicks = 0.0
    $freqHz = 1000000000.0
    $decodeMode = "unknown"
    $texArraySize = $null
    $texWidth = $null
    $texHeight = $null
    $csvLines = New-Object System.Collections.Generic.List[string]

    foreach ($ln in $lines) {
        if ([string]::IsNullOrWhiteSpace($ln)) { continue }
        if ($ln.StartsWith("#")) {
            if ($ln -match "# anchor_utc_ms=(\d+)") { [void](Try-ParseDouble $Matches[1] ([ref]$anchorUtcMs)) }
            elseif ($ln -match "# anchor_counter_ticks=(\d+)") { [void](Try-ParseDouble $Matches[1] ([ref]$anchorTicks)) }
            elseif ($ln -match "# counter_freq_hz=(\d+)") { [void](Try-ParseDouble $Matches[1] ([ref]$freqHz)) }
            elseif ($ln -match "# stream_meta .*decode_mode=([^\s]+)") { $decodeMode = $Matches[1] }
            elseif ($ln -match "# d3d11_decoder_tex ") {
                if ($ln -match "width=(\d+)") { $texWidth = [int64]$Matches[1] }
                if ($ln -match "height=(\d+)") { $texHeight = [int64]$Matches[1] }
                if ($ln -match "array_size=(\d+)") { $texArraySize = [int64]$Matches[1] }
            }
            continue
        }
        $csvLines.Add($ln)
    }

    if ($csvLines.Count -lt 2) {
        $skippedRuns.Add(("{0}: NO DATA (trace has header only, 0 frames){1}" -f $rd.Name, $(if ($launchInvalid) { ", reason=$launchInvalid" } else { "" })))
        continue
    }

    $traceRows = @($csvLines | ConvertFrom-Csv)
    $samplerRows = @()
    if (Test-Path -LiteralPath $samplerPath) {
        $rawSampler = @(Import-Csv -LiteralPath $samplerPath)
        $tmpList = New-Object System.Collections.Generic.List[object]
        foreach ($sr in $rawSampler) {
            $u = 0.0
            if (Try-ParseDouble ([string]$sr.utc_ms) ([ref]$u)) {
                $sr | Add-Member -NotePropertyName "utc_ms_num" -NotePropertyValue $u -Force
                $tmpList.Add($sr)
            }
        }
        $samplerRows = @($tmpList | Sort-Object utc_ms_num)
    }

    # Baseline after open: prefer metadata baseline, else first sampled os_private_bytes, else first ext private_bytes
    $baselinePrivate = $baselineMeta
    if ($null -eq $baselinePrivate) {
        foreach ($tr in $traceRows) {
            $v = 0.0
            if (Try-ParseDouble ([string]$tr.os_private_bytes) ([ref]$v)) {
                $baselinePrivate = $v
                break
            }
        }
    }
    if ($null -eq $baselinePrivate -and $samplerRows.Count -gt 0) {
        $v = 0.0
        if (Try-ParseDouble ([string]$samplerRows[0].private_bytes) ([ref]$v)) {
            $baselinePrivate = $v
        }
    }
    if ($null -eq $baselinePrivate) { $baselinePrivate = 0.0 }

    $analyzedCsv = New-Object System.Collections.Generic.List[string]
    $analyzedCsv.Add("frame_idx,pts_us,utc_ms,live_frames,accounted_live_bytes,os_private_bytes,os_working_set,ext_private_bytes,ext_private_ws_bytes,ext_working_set_bytes,gpu_local_bytes,gpu_nonlocal_usage,ext_gpu_shared_bytes,delta_private_vs_prev,unaccounted_bytes")

    $prevPrivate = $null
    $steadyLiveFrames = New-Object System.Collections.Generic.List[double]
    $steadyRamPerLive = New-Object System.Collections.Generic.List[double]
    $steadyUnaccounted = New-Object System.Collections.Generic.List[double]
    $steadyPoolHits = 0L
    $steadyPoolMisses = 0L
    $steadySliceSet = New-Object 'System.Collections.Generic.HashSet[long]'
    $steadyDecoderPoolBytes = New-Object System.Collections.Generic.List[double]
    $privDiffPcts = New-Object System.Collections.Generic.List[double]
    $wsDiffPcts = New-Object System.Collections.Generic.List[double]
    $gpuNonLocalDiffPcts = New-Object System.Collections.Generic.List[double]

    $inv = [System.Globalization.CultureInfo]::InvariantCulture
    $firstFrameUtc = $null

    foreach ($tr in $traceRows) {
        $tick = 0.0
        if (-not (Try-ParseDouble ([string]$tr.t_submit_ticks) ([ref]$tick))) {
            [void](Try-ParseDouble ([string]$tr.t_decode_done_ticks) ([ref]$tick))
        }
        $utcMs = $anchorUtcMs
        if ($freqHz -gt 0.0 -and $anchorTicks -gt 0.0 -and $tick -ge $anchorTicks) {
            $utcMs = $anchorUtcMs + (($tick - $anchorTicks) * 1000.0 / $freqHz)
        }
        if ($null -eq $firstFrameUtc) { $firstFrameUtc = $utcMs }
        $elapsedFromFirstSec = ($utcMs - $firstFrameUtc) / 1000.0

        $extPriv = Interpolate-Series $samplerRows $utcMs "private_bytes"
        $extPrivWs = Interpolate-Series $samplerRows $utcMs "private_ws_bytes"
        $extWs = Interpolate-Series $samplerRows $utcMs "working_set_bytes"
        $extGpuShared = Interpolate-Series $samplerRows $utcMs "gpu_proc_shared_bytes"

        $osPriv = 0.0; $hasOsPriv = Try-ParseDouble ([string]$tr.os_private_bytes) ([ref]$osPriv)
        $osWs = 0.0; $hasOsWs = Try-ParseDouble ([string]$tr.os_working_set_bytes) ([ref]$osWs)
        $gpuNonLocal = 0.0; $hasGpuNl = Try-ParseDouble ([string]$tr.gpu_nonlocal_bytes) ([ref]$gpuNonLocal)
        $acct = 0.0; [void](Try-ParseDouble ([string]$tr.accounted_live_bytes) ([ref]$acct))
        $live = 0.0; [void](Try-ParseDouble ([string]$tr.live_frames) ([ref]$live))

        $effectivePriv = if ($hasOsPriv) { $osPriv } elseif ($null -ne $extPriv) { $extPriv } else { $null }
        $deltaPrivStr = ""
        $unacctStr = ""
        $unacctVal = $null
        if ($null -ne $effectivePriv) {
            if ($null -ne $prevPrivate) {
                $deltaPrivStr = [Math]::Round($effectivePriv - $prevPrivate, 0).ToString("F0", $inv)
            }
            $prevPrivate = $effectivePriv
            $unacctVal = $effectivePriv - $acct - $baselinePrivate
            $unacctStr = [Math]::Round($unacctVal, 0).ToString("F0", $inv)
        }

        $analyzedCsv.Add(("{0},{1},{2},{3},{4},{5},{6},{7},{8},{9},{10},{11},{12},{13},{14}" -f `
            $tr.frame_idx, `
            $tr.pts_us, `
            [Math]::Round($utcMs, 2).ToString("F2", $inv), `
            $tr.live_frames, `
            $tr.accounted_live_bytes, `
            $tr.os_private_bytes, `
            $tr.os_working_set_bytes, `
            $(if ($null -ne $extPriv) { [Math]::Round($extPriv, 0).ToString("F0", $inv) } else { "" }), `
            $(if ($null -ne $extPrivWs) { [Math]::Round($extPrivWs, 0).ToString("F0", $inv) } else { "" }), `
            $(if ($null -ne $extWs) { [Math]::Round($extWs, 0).ToString("F0", $inv) } else { "" }), `
            $tr.gpu_local_bytes, `
            $tr.gpu_nonlocal_bytes, `
            $(if ($null -ne $extGpuShared) { [Math]::Round($extGpuShared, 0).ToString("F0", $inv) } else { "" }), `
            $deltaPrivStr, `
            $unacctStr))

        if ($elapsedFromFirstSec -ge $WarmupSec) {
            $steadyLiveFrames.Add($live)
            if ($live -gt 0.0 -and $null -ne $effectivePriv) {
                $steadyRamPerLive.Add(($effectivePriv - $baselinePrivate) / $live)
            }
            if ($null -ne $unacctVal) {
                $steadyUnaccounted.Add($unacctVal)
            }
            $hitFlag = 0L
            if (Try-ParseInt64 ([string]$tr.slot_hit) ([ref]$hitFlag)) {
                if ($hitFlag -eq 1) { $steadyPoolHits++ } else { $steadyPoolMisses++ }
            }
            $sliceIdx = 0L
            if (Try-ParseInt64 ([string]$tr.decoder_slice_idx) ([ref]$sliceIdx)) {
                [void]$steadySliceSet.Add($sliceIdx)
            }
            $dpBytes = 0.0
            if (Try-ParseDouble ([string]$tr.decoder_pool_bytes) ([ref]$dpBytes)) {
                $steadyDecoderPoolBytes.Add($dpBytes)
            }
            if ($hasOsPriv -and $null -ne $extPriv -and $extPriv -gt 0.0) {
                $privDiffPcts.Add(([Math]::Abs($osPriv - $extPriv) / $extPriv) * 100.0)
            }
            if ($hasOsWs -and $null -ne $extWs -and $extWs -gt 0.0) {
                $wsDiffPcts.Add(([Math]::Abs($osWs - $extWs) / $extWs) * 100.0)
            }
            if ($hasGpuNl -and $null -ne $extGpuShared -and $extGpuShared -gt 0.0) {
                $gpuNonLocalDiffPcts.Add(([Math]::Abs($gpuNonLocal - $extGpuShared) / $extGpuShared) * 100.0)
            }
        }
    }

    Set-Content -LiteralPath $outAnalyzedPath -Value $analyzedCsv -Encoding ASCII

    $validityReasons = New-Object System.Collections.Generic.List[string]
    if ($decodeMode -ne "d3d11va") { $validityReasons.Add("decode_mode=$decodeMode (not d3d11va)") }
    if ($virtualAdapter) { $validityReasons.Add("virtual_display_adapter") }
    if (-not $gpuCounterAvail -and $gpuNonLocalDiffPcts.Count -eq 0) { $validityReasons.Add("gpu_counters_unavailable") }

    $privCrossMed = Get-Percentile ($privDiffPcts.ToArray()) 50.0
    $wsCrossMed = Get-Percentile ($wsDiffPcts.ToArray()) 50.0
    $gpuCrossMed = Get-Percentile ($gpuNonLocalDiffPcts.ToArray()) 50.0
    $crossWarn = $false
    if (($null -ne $privCrossMed -and $privCrossMed -gt $CrossCheckWarnPct) -or `
        ($null -ne $wsCrossMed -and $wsCrossMed -gt $CrossCheckWarnPct) -or `
        ($null -ne $gpuCrossMed -and $gpuCrossMed -gt $CrossCheckWarnPct)) {
        $crossWarn = $true
    }

    $perRunSummaries.Add([PSCustomObject]@{
        run_dir = $rd.Name
        mode_key = $modeKey
        clip_name = $clipName
        downscale = $downscaleMode
        zero_copy = $zeroCopyMode
        gpu_pref = $gpuPref
        decode_mode = $decodeMode
        valid_for_d3d11_uma = ($validityReasons.Count -eq 0)
        validity_note = if ($validityReasons.Count -eq 0) { "VALID" } else { "INVALID: " + ($validityReasons -join "; ") }
        steady_frames = $steadyLiveFrames.Count
        live_frames_med = Get-Percentile ($steadyLiveFrames.ToArray()) 50.0
        live_frames_p95 = Get-Percentile ($steadyLiveFrames.ToArray()) 95.0
        live_frames_max = Get-Percentile ($steadyLiveFrames.ToArray()) 100.0
        ram_per_live_mib = if ($steadyRamPerLive.Count -gt 0) { (Get-Percentile ($steadyRamPerLive.ToArray()) 50.0) / 1048576.0 } else { $null }
        unaccounted_mib = if ($steadyUnaccounted.Count -gt 0) { (Get-Percentile ($steadyUnaccounted.ToArray()) 50.0) / 1048576.0 } else { $null }
        pool_hits = $steadyPoolHits
        pool_misses = $steadyPoolMisses
        distinct_slices = $steadySliceSet.Count
        tex_array_size = $texArraySize
        decoder_pool_mib = if ($steadyDecoderPoolBytes.Count -gt 0) { (Get-Percentile ($steadyDecoderPoolBytes.ToArray()) 50.0) / 1048576.0 } else { $null }
        cross_priv_diff_pct = $privCrossMed
        cross_ws_diff_pct = $wsCrossMed
        cross_gpu_diff_pct = $gpuCrossMed
        cross_warn = $crossWarn
    })
}

# --- Group by mode_key ---
$groups = @($perRunSummaries | Group-Object -Property mode_key)
$modeCsv = New-Object System.Collections.Generic.List[string]
$modeCsv.Add("mode_key,runs,valid_runs,decode_modes,ram_per_live_mib,live_frames_med,live_frames_p95,pool_hits_med,pool_misses_med,distinct_slices_med,array_size_max,decoder_pool_mib,unaccounted_mib,cross_check_warn")

$md = New-Object System.Collections.Generic.List[string]
$md.Add("# Nativis Windows Evidence Analysis Summary")
$md.Add("")
$md.Add("## 1. Environment & Validity Verdict")
$md.Add("")
$md.Add(("- OS: {0}" -f $osCaption))
$md.Add(("- Adapters: {0}" -f $adapterSummary))
$md.Add(("- D3D11VA Hardware Likely Available: **{0}**" -f $d3d11HwLikely))
$md.Add(("- Virtual Adapter Detected: **{0}**" -f $virtualAdapter))
$md.Add(("- GPU Process Memory Counter Available: **{0}**" -f $gpuCounterAvail))
if ($virtualAdapter -or (-not $d3d11HwLikely)) {
    $md.Add("")
    $md.Add("> **WARNING (VM / Non-Hardware Environment):** Results from a virtual display adapter or software decode are **INVALID** for hardware D3D11VA / UMA VRAM attribution conclusions.")
}
$md.Add("")
$md.Add("## 2. Windows Task Manager vs Trace Memory Column Guide")
$md.Add("")
$md.Add("Windows tools report four distinct metrics that are often conflated when investigating ~400 MB memory usage: **Working Set** (`WorkingSetSize`, shown in Task Manager Details -> *Working set (memory)*) is all physical RAM pages mapped into the process including DLLs/shared memory; **Private Working Set** (`PrivateWorkingSetSize`, shown in Task Manager *Processes* tab -> *Memory* and Details -> *Memory (active private working set)*) counts only RAM pages exclusively owned by the process and not backed by shared mappings; **Private Bytes / Commit Size** (`PrivateUsage`, shown in Task Manager Details -> *Commit size*) is all virtual memory committed to the process (including paged-out commit and system RAM backing dynamic staging buffers); and **Dedicated vs Shared GPU Memory** (`IDXGIAdapter3` / `GPU Process Memory` counter -> Task Manager *Dedicated GPU memory* vs *Shared GPU memory*) distinguishes VRAM owned on discrete adapters (`gpu_local_bytes`) from WDDM system-memory allocations (`gpu_nonlocal_bytes`) mapped for GPU/UMA access (such as D3D11VA decode texture arrays and dynamic upload textures). On an Intel/AMD UMA laptop, D3D11VA decode pools typically appear under **Shared GPU memory** (and optionally OS Commit) rather than discrete Dedicated VRAM.")
$md.Add("")
$md.Add("## 3. Steady-State Summary Per Mode (median [min-max] after warmup=${WarmupSec}s)")
$md.Add("")
$md.Add("| Mode | Runs (Valid) | RAM/Live (MiB) | Live Frames (med / p95) | Pool Hits / Misses | Slices Used / ArraySize | Decoder Pool (MiB) | Unaccounted (MiB) | Cross-Check |")
$md.Add("|---|---|---|---|---|---|---|---|---|")

$inv = [System.Globalization.CultureInfo]::InvariantCulture
foreach ($g in $groups) {
    $items = @($g.Group)
    $validCount = @($items | Where-Object { $_.valid_for_d3d11_uma }).Count
    $decModes = (@($items | ForEach-Object { $_.decode_mode } | Select-Object -Unique)) -join ","
    $ramVals = @($items | Where-Object { $null -ne $_.ram_per_live_mib } | ForEach-Object { [double]$_.ram_per_live_mib })
    $liveMeds = @($items | Where-Object { $null -ne $_.live_frames_med } | ForEach-Object { [double]$_.live_frames_med })
    $liveP95s = @($items | Where-Object { $null -ne $_.live_frames_p95 } | ForEach-Object { [double]$_.live_frames_p95 })
    $hitsVals = @($items | ForEach-Object { [double]$_.pool_hits })
    $missVals = @($items | ForEach-Object { [double]$_.pool_misses })
    $sliceVals = @($items | ForEach-Object { [double]$_.distinct_slices })
    $arrVals = @($items | Where-Object { $null -ne $_.tex_array_size } | ForEach-Object { [double]$_.tex_array_size })
    $poolVals = @($items | Where-Object { $null -ne $_.decoder_pool_mib } | ForEach-Object { [double]$_.decoder_pool_mib })
    $unacctVals = @($items | Where-Object { $null -ne $_.unaccounted_mib } | ForEach-Object { [double]$_.unaccounted_mib })
    $anyWarn = @($items | Where-Object { $_.cross_warn }).Count -gt 0

    $ramFmt = Format-MedianMinMax $ramVals "F2"
    $liveMedFmt = Format-MedianMinMax $liveMeds "F1"
    $liveP95Fmt = Format-MedianMinMax $liveP95s "F1"
    $hitsFmt = Format-MedianMinMax $hitsVals "F0"
    $missFmt = Format-MedianMinMax $missVals "F0"
    $sliceFmt = Format-MedianMinMax $sliceVals "F0"
    $arrMax = if ($arrVals.Count -gt 0) { (@($arrVals | Sort-Object)[-1]).ToString("F0", $inv) } else { "N/A" }
    $poolFmt = Format-MedianMinMax $poolVals "F1"
    $unacctFmt = Format-MedianMinMax $unacctVals "F1"
    $warnText = if ($anyWarn) { "WARN (> ${CrossCheckWarnPct}%)" } else { "OK" }
    $validNote = if ($validCount -eq 0) { "INVALID ($decModes)" } else { "$($items.Count) ($validCount valid)" }

    $md.Add("| $($g.Name) | $validNote | $ramFmt | $liveMedFmt / $liveP95Fmt | $hitsFmt / $missFmt | $sliceFmt / $arrMax | $poolFmt | $unacctFmt | $warnText |")
    $modeCsv.Add(('"{0}",{1},{2},"{3}","{4}","{5}","{6}","{7}","{8}","{9}",{10},"{11}","{12}",{13}' -f `
        $g.Name, $items.Count, $validCount, $decModes, $ramFmt, $liveMedFmt, $liveP95Fmt, $hitsFmt, $missFmt, $sliceFmt, $arrMax, $poolFmt, $unacctFmt, $anyWarn))
}

$md.Add("")
$md.Add("## 4. Per-Run Validity & Cross-Check Details")
$md.Add("")
if ($skippedRuns.Count -gt 0) {
    $md.Add(("**WARNING: {0} of {1} run(s) produced no frames and are excluded from every table above.**" -f $skippedRuns.Count, $runDirs.Count))
    $md.Add("")
    foreach ($sk in $skippedRuns) { $md.Add("- $sk") }
    $md.Add("")
}
foreach ($r in $perRunSummaries) {
    $privD = if ($null -ne $r.cross_priv_diff_pct) { $r.cross_priv_diff_pct.ToString("F1", $inv) + "%" } else { "N/A" }
    $wsD = if ($null -ne $r.cross_ws_diff_pct) { $r.cross_ws_diff_pct.ToString("F1", $inv) + "%" } else { "N/A" }
    $gpuD = if ($null -ne $r.cross_gpu_diff_pct) { $r.cross_gpu_diff_pct.ToString("F1", $inv) + "%" } else { "N/A" }
    $md.Add(("- **{0}**: `{1}` | frames_after_warmup={2} | cross_diff(priv={3}, ws={4}, gpu_shared={5})" -f $r.run_dir, $r.validity_note, $r.steady_frames, $privD, $wsD, $gpuD))
}

Set-Content -LiteralPath (Join-Path $OutDir "summary.md") -Value $md -Encoding ASCII
Set-Content -LiteralPath (Join-Path $OutDir "mode-summary.csv") -Value $modeCsv -Encoding ASCII

Write-Host ("Analysis complete: " + (Join-Path $OutDir "summary.md"))
