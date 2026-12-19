<#
.SYNOPSIS
    Analyzes Nativis Windows evidence bundles produced by win-suite.ps1 (PS 5.1 compatible).
.DESCRIPTION
    Computes user-visible metrics (CPU %, cycles/s, Private Working Set dual cross-check,
    Task Manager per-LUID GPU % & engine, GPU dedicated/shared memory, system-wide RAM delta,
    DWM/Explorer deltas, presentation cadence, decoder pool metrics, memory region/module attribution,
    long-run slopes, Pareto dominance ladder, and counter cross-checks).
    Outputs summary.md (14 sections), results.csv, results.json, and coverage.json.
    Includes -SelfTest exercising >= 24 synthetic runs with known leak slopes, dominated configs,
    invalid runs, noisy runs, pause states, and GPU counter mismatches.
#>
[CmdletBinding()]
param(
    [string]$EvidenceDir = "",
    [double]$WarmupSec = 10.0,
    [double]$FpsGate = 29.5,
    [double]$CrossCheckWarnPct = 15.0,
    [string]$OutDir = "",
    [switch]$SelfTest
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# --- Numeric & Statistics Helpers (PS 5.1 pure ASCII) ---
function Try-ParseDouble {
    param([string]$s, [ref]$outVal)
    if ([string]::IsNullOrWhiteSpace($s)) { return $false }
    $v = 0.0
    $ok = [double]::TryParse($s.Trim(), [System.Globalization.NumberStyles]::Float, [System.Globalization.CultureInfo]::InvariantCulture, [ref]$v)
    if ($ok) { $outVal.Value = $v }
    return $ok
}

function Get-Percentile {
    param([double[]]$Values, [double]$Pct)
    if ($null -eq $Values -or $Values.Count -eq 0) { return $null }
    $sorted = @($Values | Sort-Object)
    if ($sorted.Count -eq 1) { return [double]$sorted[0] }
    $rank = ($Pct / 100.0) * ($sorted.Count - 1)
    $lo = [int][Math]::Floor($rank)
    $hi = [int][Math]::Ceiling($rank)
    if ($lo -eq $hi) { return [double]$sorted[$lo] }
    $frac = $rank - $lo
    return [double]$sorted[$lo] + ([double]$sorted[$hi] - [double]$sorted[$lo]) * $frac
}

function Get-Mean {
    param([double[]]$Values)
    if ($null -eq $Values -or $Values.Count -eq 0) { return $null }
    $sum = 0.0
    foreach ($x in $Values) { $sum += [double]$x }
    return ($sum / [double]$Values.Count)
}

function Format-MedianMinMax {
    param([double[]]$Values, [string]$Fmt = "N1")
    if ($null -eq $Values -or $Values.Count -eq 0) { return "N/A" }
    $sorted = @($Values | Sort-Object)
    $med = Get-Percentile $sorted 50.0
    $inv = [System.Globalization.CultureInfo]::InvariantCulture
    return ("{0} [{1}-{2}] (N={3})" -f $med.ToString($Fmt, $inv), $sorted[0].ToString($Fmt, $inv), $sorted[$sorted.Count - 1].ToString($Fmt, $inv), $sorted.Count)
}

function Format-NumOrNa {
    param($Val, [string]$Fmt = "N1")
    if ($null -eq $Val) { return "N/A" }
    $inv = [System.Globalization.CultureInfo]::InvariantCulture
    return ([double]$Val).ToString($Fmt, $inv)
}

function Compute-LinearSlopePerHour {
    param([double[]]$XsSec, [double[]]$YsVal)
    if ($null -eq $XsSec -or $null -eq $YsVal -or $XsSec.Count -lt 3 -or $YsVal.Count -ne $XsSec.Count) {
        return @{ slope_per_hr = $null; window_sec = 0.0; n = 0 }
    }
    $n = $XsSec.Count
    $x0 = $XsSec[0]
    $sx = 0.0; $sy = 0.0; $sxx = 0.0; $sxy = 0.0
    for ($i = 0; $i -lt $n; $i++) {
        $x = $XsSec[$i] - $x0
        $y = $YsVal[$i]
        $sx += $x; $sy += $y; $sxx += ($x * $x); $sxy += ($x * $y)
    }
    $denom = ($n * $sxx) - ($sx * $sx)
    if ([Math]::Abs($denom) -lt 1e-9) {
        return @{ slope_per_hr = 0.0; window_sec = ($XsSec[$n - 1] - $x0); n = $n }
    }
    $slopePerSec = (($n * $sxy) - ($sx * $sy)) / $denom
    return @{
        slope_per_hr = [Math]::Round($slopePerSec * 3600.0, 4)
        window_sec = [Math]::Round($XsSec[$n - 1] - $x0, 1)
        n = $n
    }
}

function Parse-TraceKeyValues {
    param([string]$Line)
    $map = @{}
    foreach ($tok in ($Line -split "\s+")) {
        if ($tok -match "^([A-Za-z0-9_]+)=(.*)$") {
            $map[$Matches[1]] = $Matches[2]
        }
    }
    return $map
}

function Normalize-Luid {
    param([string]$LuidRaw)
    if ([string]::IsNullOrWhiteSpace($LuidRaw)) { return "" }
    $s = $LuidRaw.Trim().ToLowerInvariant()
    if ($s -match "^0x([0-9a-f]+)_0x([0-9a-f]+)$") {
        $hi = [Convert]::ToUInt64($Matches[1], 16)
        $lo = [Convert]::ToUInt64($Matches[2], 16)
        return ("0x{0:x8}{1:x8}" -f $hi, $lo)
    }
    if ($s -match "^0x([0-9a-f]{1,16})$") {
        $v = [Convert]::ToUInt64($Matches[1], 16)
        return ("0x{0:x16}" -f $v)
    }
    return $s
}

function Safe-ImportCsv {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path)) { return @() }
    $lines = @(Get-Content -LiteralPath $Path -ErrorAction SilentlyContinue)
    if ($lines.Count -lt 2) { return @() }
    return @($lines | ConvertFrom-Csv)
}

function Write-JsonAscii {
    param([object]$Obj, [string]$Path, [int]$Depth = 6)
    $json = $Obj | ConvertTo-Json -Depth $Depth
    Set-Content -LiteralPath $Path -Value $json -Encoding ASCII
}

# --- Per-Run Analyzer ---
function Invoke-AnalyzeSingleRun {
    param([System.IO.DirectoryInfo]$RunDirInfo, [double]$DefaultWarmup)
    $dir = $RunDirInfo.FullName
    $metaPath = Join-Path $dir "run-meta.json"
    $meta = $null
    if (Test-Path -LiteralPath $metaPath) {
        $meta = Get-Content -LiteralPath $metaPath -Raw | ConvertFrom-Json
    }

    $scenario = if ($null -ne $meta -and $null -ne $meta.PSObject.Properties["scenario"]) { [string]$meta.scenario } else { "S2a" }
    $label = if ($null -ne $meta -and $null -ne $meta.PSObject.Properties["label"]) { [string]$meta.label } else { $RunDirInfo.Name }
    $clipId = if ($null -ne $meta -and $null -ne $meta.PSObject.Properties["clip_id"]) { [string]$meta.clip_id } else { "unknown" }
    $downscale = if ($null -ne $meta -and $null -ne $meta.PSObject.Properties["downscale"]) { [string]$meta.downscale } else { "auto" }
    $zeroCopy = if ($null -ne $meta -and $null -ne $meta.PSObject.Properties["zero_copy"]) { [string]$meta.zero_copy } else { "0" }
    $gpuPref = if ($null -ne $meta -and $null -ne $meta.PSObject.Properties["gpu_pref"]) { [string]$meta.gpu_pref } else { "minimum_power" }
    $decodeReq = if ($null -ne $meta -and $null -ne $meta.PSObject.Properties["decode"]) { [string]$meta.decode } else { "auto" }
    $targetRes = if ($null -ne $meta -and $null -ne $meta.PSObject.Properties["target_res"]) { [string]$meta.target_res } else { "" }
    $poolKnob = if ($null -ne $meta -and $null -ne $meta.PSObject.Properties["pool_size"]) { [string]$meta.pool_size } else { "" }
    $roundNum = if ($null -ne $meta -and $null -ne $meta.PSObject.Properties["round"]) { [int]$meta.round } else { 1 }
    $warmSec = if ($null -ne $meta -and $null -ne $meta.PSObject.Properties["warmup_sec"]) { [double]$meta.warmup_sec } else { $DefaultWarmup }
    $valid = if ($null -ne $meta -and $null -ne $meta.PSObject.Properties["valid"]) { [bool]$meta.valid } else { $true }
    $invReason = if ($null -ne $meta -and $null -ne $meta.PSObject.Properties["invalid_reason"]) { [string]$meta.invalid_reason } else { "" }

    # Parse trace-frames.csv comments + rows
    $tracePath = Join-Path $dir "trace-frames.csv"
    $freqHz = 10000000.0
    $dxgiAdapterName = ""
    $dxgiAdapterLuid = ""
    $dxgiVendorId = ""
    $decodeMode = "unknown"
    $codecName = ""
    $codecProfile = ""
    $streamFps = 0.0
    $initPoolSize = 0
    $poolSliceBytes = 0.0
    $poolTotalBytes = 0.0
    $decoderErrors = 0
    $framesDropped = 0
    $framesSkipped = 0
    $getFormatFallbacks = 0
    $maxSlicesInFlight = 0
    $presentCalls = 0
    $presentNew = 0
    $presentRepeat = 0
    $presentBlockP50s = New-Object System.Collections.Generic.List[double]
    $presentBlockP99s = New-Object System.Collections.Generic.List[double]
    $pauseT = $null; $resumeT = $null; $firstPresentAfterResumeT = $null; $pauseReason = ""
    $distinctSlices = @{}
    $presentTicksList = New-Object System.Collections.Generic.List[double]
    $latDecToPresMs = New-Object System.Collections.Generic.List[double]
    $inAppLocalBytes = New-Object System.Collections.Generic.List[double]
    $inAppNonLocalBytes = New-Object System.Collections.Generic.List[double]
    $slotBytesNom = 0.0
    $traceCsvLines = New-Object System.Collections.Generic.List[string]

    if (Test-Path -LiteralPath $tracePath) {
        foreach ($ln in (Get-Content -LiteralPath $tracePath -ErrorAction SilentlyContinue)) {
            if ($ln.StartsWith("#")) {
                $body = $ln.Substring(1).Trim()
                $kv = Parse-TraceKeyValues $body
                if ($body.StartsWith("counter_freq_hz=")) {
                    $v = 0.0; if (Try-ParseDouble $kv["counter_freq_hz"] ([ref]$v)) { if ($v -gt 0) { $freqHz = $v } }
                } elseif ($body.StartsWith("dxgi_adapter ")) {
                    if ($kv.ContainsKey("name")) { $dxgiAdapterName = $kv["name"] }
                    if ($kv.ContainsKey("vendor_id")) { $dxgiVendorId = $kv["vendor_id"] }
                    if ($kv.ContainsKey("luid")) { $dxgiAdapterLuid = Normalize-Luid $kv["luid"] }
                } elseif ($body.StartsWith("stream_meta ")) {
                    if ($kv.ContainsKey("decode_mode")) { $decodeMode = $kv["decode_mode"] }
                    if ($kv.ContainsKey("codec_name")) { $codecName = $kv["codec_name"] }
                    if ($kv.ContainsKey("profile")) { $codecProfile = $kv["profile"] }
                    if ($kv.ContainsKey("fps")) { $v = 0.0; if (Try-ParseDouble $kv["fps"] ([ref]$v)) { $streamFps = $v } }
                    if ($kv.ContainsKey("decoder_initial_pool_size")) { $v = 0.0; if (Try-ParseDouble $kv["decoder_initial_pool_size"] ([ref]$v)) { $initPoolSize = [int]$v } }
                    elseif ($kv.ContainsKey("hw_pool_initial_size")) { $v = 0.0; if (Try-ParseDouble $kv["hw_pool_initial_size"] ([ref]$v)) { $initPoolSize = [int]$v } }
                } elseif ($body.StartsWith("stream_counters ")) {
                    $v = 0.0
                    if ($kv.ContainsKey("decoder_errors") -and (Try-ParseDouble $kv["decoder_errors"] ([ref]$v))) { $decoderErrors = [int]$v }
                    if ($kv.ContainsKey("frames_dropped") -and (Try-ParseDouble $kv["frames_dropped"] ([ref]$v))) { $framesDropped = [int]$v }
                    if ($kv.ContainsKey("frames_skipped") -and (Try-ParseDouble $kv["frames_skipped"] ([ref]$v))) { $framesSkipped = [int]$v }
                    if ($kv.ContainsKey("get_format_fallbacks") -and (Try-ParseDouble $kv["get_format_fallbacks"] ([ref]$v))) { $getFormatFallbacks = [int]$v }
                    if ($kv.ContainsKey("max_simultaneous_slices_in_flight") -and (Try-ParseDouble $kv["max_simultaneous_slices_in_flight"] ([ref]$v))) { $maxSlicesInFlight = [int]$v }
                } elseif ($body.StartsWith("present_stats ")) {
                    $v = 0.0
                    if ($kv.ContainsKey("calls") -and (Try-ParseDouble $kv["calls"] ([ref]$v))) { $presentCalls += [int]$v }
                    if ($kv.ContainsKey("new") -and (Try-ParseDouble $kv["new"] ([ref]$v))) { $presentNew += [int]$v }
                    if ($kv.ContainsKey("repeat") -and (Try-ParseDouble $kv["repeat"] ([ref]$v))) { $presentRepeat += [int]$v }
                    if ($kv.ContainsKey("block_us_p50") -and (Try-ParseDouble $kv["block_us_p50"] ([ref]$v))) { $presentBlockP50s.Add($v) }
                    if ($kv.ContainsKey("block_us_p99") -and (Try-ParseDouble $kv["block_us_p99"] ([ref]$v))) { $presentBlockP99s.Add($v) }
                } elseif ($body.StartsWith("throttler ")) {
                    $v = 0.0
                    if ($kv["event"] -eq "pause") {
                        $pauseReason = $kv["reason"]
                        if (Try-ParseDouble $kv["t"] ([ref]$v)) { $pauseT = $v }
                    } elseif ($kv["event"] -eq "resume") {
                        if (Try-ParseDouble $kv["t"] ([ref]$v)) { $resumeT = $v }
                    }
                } elseif ($body.StartsWith("first_present_after_resume ")) {
                    $v = 0.0
                    if (Try-ParseDouble $kv["t"] ([ref]$v)) { $firstPresentAfterResumeT = $v }
                }
            } elseif (-not [string]::IsNullOrWhiteSpace($ln)) {
                $traceCsvLines.Add($ln)
            }
        }
    }

    $traceRows = if ($traceCsvLines.Count -ge 2) { @($traceCsvLines | ConvertFrom-Csv) } else { @() }
    foreach ($tr in $traceRows) {
        $sIdx = [string]$tr.decoder_slice_idx
        if (-not [string]::IsNullOrWhiteSpace($sIdx)) { $distinctSlices[$sIdx] = $true }
        $v = 0.0
        if (Try-ParseDouble ([string]$tr.decoder_slice_bytes) ([ref]$v)) { $poolSliceBytes = $v }
        if (Try-ParseDouble ([string]$tr.decoder_pool_bytes) ([ref]$v)) { $poolTotalBytes = $v }
        if (Try-ParseDouble ([string]$tr.slot_bytes) ([ref]$v)) { if ($v -gt 0) { $slotBytesNom = $v } }
        $tp = 0.0; $td = 0.0
        if (Try-ParseDouble ([string]$tr.t_present_ticks) ([ref]$tp)) {
            $presentTicksList.Add($tp)
            if (Try-ParseDouble ([string]$tr.t_decode_done_ticks) ([ref]$td)) {
                if ($tp -ge $td) { $latDecToPresMs.Add((($tp - $td) / $freqHz) * 1000.0) }
            }
        }
        if (Try-ParseDouble ([string]$tr.gpu_local_bytes) ([ref]$v)) { $inAppLocalBytes.Add($v) }
        if (Try-ParseDouble ([string]$tr.gpu_nonlocal_bytes) ([ref]$v)) { $inAppNonLocalBytes.Add($v) }
    }

    # Presentation intervals & fps
    $presIntervalsMs = New-Object System.Collections.Generic.List[double]
    $publishFps = $null
    if ($presentTicksList.Count -ge 2) {
        $totSpanSec = ($presentTicksList[$presentTicksList.Count - 1] - $presentTicksList[0]) / $freqHz
        if ($totSpanSec -gt 0.1) { $publishFps = ($presentTicksList.Count - 1) / $totSpanSec }
        for ($i = 1; $i -lt $presentTicksList.Count; $i++) {
            $dtMs = (($presentTicksList[$i] - $presentTicksList[$i - 1]) / $freqHz) * 1000.0
            if ($dtMs -ge 0) { $presIntervalsMs.Add($dtMs) }
        }
    }
    $nomFrameMs = if ($streamFps -gt 1.0) { 1000.0 / $streamFps } else { 33.333 }
    $gt15 = 0; $gt20 = 0
    foreach ($iv in $presIntervalsMs) {
        if ($iv -gt ($nomFrameMs * 1.5)) { $gt15++ }
        if ($iv -gt ($nomFrameMs * 2.0)) { $gt20++ }
    }
    $resumeLatMs = $null
    if ($null -ne $resumeT -and $null -ne $firstPresentAfterResumeT -and $firstPresentAfterResumeT -ge $resumeT) {
        $resumeLatMs = (($firstPresentAfterResumeT - $resumeT) / $freqHz) * 1000.0
    }

    # Sample CSV parsing + warmup filtering
    $samplerRows = Safe-ImportCsv (Join-Path $dir "sampler.csv")
    $tMin = $null
    foreach ($sr in $samplerRows) {
        $tv = 0.0
        if (Try-ParseDouble ([string]$sr.utc_ms) ([ref]$tv)) {
            if ($null -eq $tMin -or $tv -lt $tMin) { $tMin = $tv }
        }
    }
    $steadyCutoff = if ($null -ne $tMin -and $scenario -ne "S0") { $tMin + ($warmSec * 1000.0) } else { 0.0 }
    # If short synthetic/test trace is shorter than warmup+1s, keep second half
    $tMax = $tMin
    foreach ($sr in $samplerRows) {
        $tv = 0.0
        if (Try-ParseDouble ([string]$sr.utc_ms) ([ref]$tv)) { if ($null -eq $tMax -or $tv -gt $tMax) { $tMax = $tv } }
    }
    if ($null -ne $tMin -and $null -ne $tMax -and $tMax -lt ($steadyCutoff + 1000.0)) {
        $steadyCutoff = $tMin + (($tMax - $tMin) * 0.25)
    }

    $natCpu = New-Object System.Collections.Generic.List[double]
    $natCyc = New-Object System.Collections.Generic.List[double]
    $natPriv = New-Object System.Collections.Generic.List[double]
    $natWs = New-Object System.Collections.Generic.List[double]
    $natEx2 = New-Object System.Collections.Generic.List[double]
    $natQws = New-Object System.Collections.Generic.List[double]
    $natPv2 = New-Object System.Collections.Generic.List[double]
    $natHnd = New-Object System.Collections.Generic.List[double]
    $natThr = New-Object System.Collections.Generic.List[double]
    $natGdi = New-Object System.Collections.Generic.List[double]
    $natUsr = New-Object System.Collections.Generic.List[double]
    $natTsSec = New-Object System.Collections.Generic.List[double]
    $dwmCpu = New-Object System.Collections.Generic.List[double]
    $dwmPrivWs = New-Object System.Collections.Generic.List[double]
    $expCpu = New-Object System.Collections.Generic.List[double]
    $expPrivWs = New-Object System.Collections.Generic.List[double]
    $samplerCpuList = New-Object System.Collections.Generic.List[double]
    $runNoisy = $false

    $natPidSet = @{}
    $natTickMap = @{}
    foreach ($sr in $samplerRows) {
        $role = [string]$sr.proc_role
        if ($role -like "nativis*") {
            $pidStr = ([string]$sr.pid).Trim()
            if (-not [string]::IsNullOrWhiteSpace($pidStr)) { $natPidSet[$pidStr] = $true }
        }
        $tv = 0.0
        if (-not (Try-ParseDouble ([string]$sr.utc_ms) ([ref]$tv))) { continue }
        if ($tv -lt $steadyCutoff) { continue }
        if (([string]$sr.noisy) -eq "1") { $runNoisy = $true }
        $sv = 0.0
        if (Try-ParseDouble ([string]$sr.sampler_cpu_pct) ([ref]$sv)) { $samplerCpuList.Add($sv) }
        $v = 0.0
        if ($role -like "nativis*") {
            $tk = [int64]$tv
            if (-not $natTickMap.ContainsKey($tk)) {
                $natTickMap[$tk] = @{
                    ts = (($tv - $steadyCutoff) / 1000.0)
                    cpu = 0.0; has_cpu = $false
                    cyc = 0.0; has_cyc = $false
                    priv = 0.0; has_priv = $false
                    ws = 0.0; has_ws = $false
                    ex2 = 0.0; has_ex2 = $false
                    qws = 0.0; has_qws = $false
                    pv2 = 0.0; has_pv2 = $false
                    hnd = 0.0; has_hnd = $false
                    thr = 0.0; has_thr = $false
                    gdi = 0.0; has_gdi = $false
                    usr = 0.0; has_usr = $false
                }
            }
            $acc = $natTickMap[$tk]
            if (Try-ParseDouble ([string]$sr.cpu_pct) ([ref]$v)) { $acc.cpu += $v; $acc.has_cpu = $true }
            if (Try-ParseDouble ([string]$sr.cycles_per_sec) ([ref]$v)) { $acc.cyc += $v; $acc.has_cyc = $true }
            if (Try-ParseDouble ([string]$sr.private_bytes) ([ref]$v)) { $acc.priv += ($v / 1048576.0); $acc.has_priv = $true }
            if (Try-ParseDouble ([string]$sr.working_set_bytes) ([ref]$v)) { $acc.ws += ($v / 1048576.0); $acc.has_ws = $true }
            if (Try-ParseDouble ([string]$sr.private_ws_ex2_bytes) ([ref]$v)) { $acc.ex2 += ($v / 1048576.0); $acc.has_ex2 = $true }
            if (Try-ParseDouble ([string]$sr.private_ws_qws_bytes) ([ref]$v)) { $acc.qws += ($v / 1048576.0); $acc.has_qws = $true }
            if ($null -ne $sr.PSObject.Properties["private_ws_pv2_bytes"] -and (Try-ParseDouble ([string]$sr.private_ws_pv2_bytes) ([ref]$v))) { $acc.pv2 += ($v / 1048576.0); $acc.has_pv2 = $true }
            if (Try-ParseDouble ([string]$sr.handles) ([ref]$v)) { $acc.hnd += $v; $acc.has_hnd = $true }
            if (Try-ParseDouble ([string]$sr.threads) ([ref]$v)) { $acc.thr += $v; $acc.has_thr = $true }
            if (Try-ParseDouble ([string]$sr.gdi_objs) ([ref]$v)) { $acc.gdi += $v; $acc.has_gdi = $true }
            if (Try-ParseDouble ([string]$sr.user_objs) ([ref]$v)) { $acc.usr += $v; $acc.has_usr = $true }
        } elseif ($role -eq "dwm") {
            if (Try-ParseDouble ([string]$sr.cpu_pct) ([ref]$v)) { $dwmCpu.Add($v) }
            if (Try-ParseDouble ([string]$sr.private_ws_qws_bytes) ([ref]$v)) { $dwmPrivWs.Add($v / 1048576.0) }
            elseif (Try-ParseDouble ([string]$sr.private_bytes) ([ref]$v)) { $dwmPrivWs.Add($v / 1048576.0) }
        } elseif ($role -eq "explorer") {
            if (Try-ParseDouble ([string]$sr.cpu_pct) ([ref]$v)) { $expCpu.Add($v) }
            if (Try-ParseDouble ([string]$sr.private_ws_qws_bytes) ([ref]$v)) { $expPrivWs.Add($v / 1048576.0) }
            elseif (Try-ParseDouble ([string]$sr.private_bytes) ([ref]$v)) { $expPrivWs.Add($v / 1048576.0) }
        }
    }

    foreach ($tk in ($natTickMap.Keys | Sort-Object)) {
        $acc = $natTickMap[$tk]
        $natTsSec.Add([double]$acc.ts)
        if ($acc.has_cpu) { $natCpu.Add([double]$acc.cpu) }
        if ($acc.has_cyc) { $natCyc.Add([double]$acc.cyc) }
        if ($acc.has_priv) { $natPriv.Add([double]$acc.priv) }
        if ($acc.has_ws) { $natWs.Add([double]$acc.ws) }
        if ($acc.has_ex2) { $natEx2.Add([double]$acc.ex2) }
        if ($acc.has_qws) { $natQws.Add([double]$acc.qws) }
        if ($acc.has_pv2) { $natPv2.Add([double]$acc.pv2) }
        if ($acc.has_hnd) { $natHnd.Add([double]$acc.hnd) }
        if ($acc.has_thr) { $natThr.Add([double]$acc.thr) }
        if ($acc.has_gdi) { $natGdi.Add([double]$acc.gdi) }
        if ($acc.has_usr) { $natUsr.Add([double]$acc.usr) }
    }

    # Authoritative PWS (prefer QWS -> PV2 -> EX2)
    $pwsActiveList = $natEx2
    if ($natQws.Count -gt 0) { $pwsActiveList = $natQws } elseif ($natPv2.Count -gt 0) { $pwsActiveList = $natPv2 }
    $pwsMethodDiffPct = $null
    $pwsCrossStatus = "N/A"
    if ($natQws.Count -gt 0 -and ($natPv2.Count -gt 0 -or $natEx2.Count -gt 0)) {
        $mQ = Get-Percentile $natQws 50.0
        $otherList = if ($natPv2.Count -gt 0) { $natPv2 } else { $natEx2 }
        $mO = Get-Percentile $otherList 50.0
        $denom = [Math]::Max(1.0, $mQ)
        $pwsMethodDiffPct = [Math]::Round(([Math]::Abs($mQ - $mO) / $denom) * 100.0, 2)
        $pwsCrossStatus = if ($pwsMethodDiffPct -gt 2.0) { "WARN" } else { "PASS" }
    }

    # Explicit per-(luid, engtype) GPU aggregation strictly for nativis PIDs in steady window
    $gpuEngRows = Safe-ImportCsv (Join-Path $dir "gpu-engine.csv")
    $engTickSum = @{}
    foreach ($er in $gpuEngRows) {
        $rPid = ([string]$er.pid).Trim()
        if ($natPidSet.Count -gt 0 -and (-not $natPidSet.ContainsKey($rPid))) { continue }
        $tv = 0.0; $uv = 0.0
        if (-not (Try-ParseDouble ([string]$er.utc_ms) ([ref]$tv))) { continue }
        if ($tv -lt $steadyCutoff) { continue }
        if (-not (Try-ParseDouble ([string]$er.util_pct) ([ref]$uv))) { continue }
        $lu = Normalize-Luid ([string]$er.luid)
        $et = ([string]$er.engtype).Trim()
        if ([string]::IsNullOrWhiteSpace($et)) { $et = "Other" }
        $tickKey = ([string][int64]$tv) + "|" + $lu + "|" + $et
        if ($engTickSum.ContainsKey($tickKey)) { $engTickSum[$tickKey] += $uv } else { $engTickSum[$tickKey] = $uv }
    }
    $engTotalsByType = @{}
    foreach ($tk in $engTickSum.Keys) {
        $parts = $tk -split "\|"
        $etKey = $parts[1] + "|" + $parts[2]
        if (-not $engTotalsByType.ContainsKey($etKey)) { $engTotalsByType[$etKey] = New-Object System.Collections.Generic.List[double] }
        $engTotalsByType[$etKey].Add($engTickSum[$tk])
    }
    $taskMgrGpuPct = 0.0
    $taskMgrGpuEngine = "none"
    $engMedians = @{}
    foreach ($ek in $engTotalsByType.Keys) {
        $med = Get-Mean $engTotalsByType[$ek]
        if ($null -eq $med) { $med = 0.0 }
        $p2 = $ek -split "\|"
        $etName = $p2[1]
        if ($engMedians.ContainsKey($etName)) { $engMedians[$etName] += $med } else { $engMedians[$etName] = $med }
        if ($med -gt $taskMgrGpuPct) { $taskMgrGpuPct = $med; $taskMgrGpuEngine = $etName }
    }

    # Explicit per-LUID GPU Process Memory strictly for nativis PIDs (sum tree per tick per LUID)
    $gpuProcRows = Safe-ImportCsv (Join-Path $dir "gpu-proc-mem.csv")
    $gpuProcTickDed = @{}
    $gpuProcTickShr = @{}
    foreach ($gr in $gpuProcRows) {
        $rPid = ([string]$gr.pid).Trim()
        if ($natPidSet.Count -gt 0 -and (-not $natPidSet.ContainsKey($rPid))) { continue }
        $tv = 0.0; $bv = 0.0
        if (-not (Try-ParseDouble ([string]$gr.utc_ms) ([ref]$tv))) { continue }
        if ($tv -lt $steadyCutoff) { continue }
        if (-not (Try-ParseDouble ([string]$gr.bytes) ([ref]$bv))) { continue }
        $lu = Normalize-Luid ([string]$gr.luid)
        $kind = ([string]$gr.kind).Trim()
        $mb = $bv / 1048576.0
        $gk = ([string][int64]$tv) + "|" + $lu
        if ($kind -eq "Dedicated") {
            if ($gpuProcTickDed.ContainsKey($gk)) { $gpuProcTickDed[$gk] += $mb } else { $gpuProcTickDed[$gk] = $mb }
        } elseif ($kind -eq "Shared") {
            if ($gpuProcTickShr.ContainsKey($gk)) { $gpuProcTickShr[$gk] += $mb } else { $gpuProcTickShr[$gk] = $mb }
        }
    }
    $gpuProcDed = @{}
    $gpuProcShr = @{}
    foreach ($gk in $gpuProcTickDed.Keys) {
        $lu = ($gk -split "\|")[1]
        if (-not $gpuProcDed.ContainsKey($lu)) { $gpuProcDed[$lu] = New-Object System.Collections.Generic.List[double] }
        $gpuProcDed[$lu].Add($gpuProcTickDed[$gk])
    }
    foreach ($gk in $gpuProcTickShr.Keys) {
        $lu = ($gk -split "\|")[1]
        if (-not $gpuProcShr.ContainsKey($lu)) { $gpuProcShr[$lu] = New-Object System.Collections.Generic.List[double] }
        $gpuProcShr[$lu].Add($gpuProcTickShr[$gk])
    }
    $gpuProcDedMed = @{}
    $gpuProcShrMed = @{}
    $extDedMb = 0.0; $extShrMb = 0.0
    foreach ($lu in $gpuProcDed.Keys) {
        $m = Get-Percentile $gpuProcDed[$lu] 50.0
        $gpuProcDedMed[$lu] = $m
        $extDedMb += $m
    }
    foreach ($lu in $gpuProcShr.Keys) {
        $m = Get-Percentile $gpuProcShr[$lu] 50.0
        $gpuProcShrMed[$lu] = $m
        $extShrMb += $m
    }

    $targetLuid = if (-not [string]::IsNullOrWhiteSpace($dxgiAdapterLuid)) { $dxgiAdapterLuid } elseif ($gpuProcShrMed.Keys.Count -gt 0) { @($gpuProcShrMed.Keys)[0] } else { "" }
    $targetDedMb = if ($targetLuid -ne "" -and $gpuProcDedMed.ContainsKey($targetLuid)) { [double]$gpuProcDedMed[$targetLuid] } else { 0.0 }
    $targetShrMb = if ($targetLuid -ne "" -and $gpuProcShrMed.ContainsKey($targetLuid)) { [double]$gpuProcShrMed[$targetLuid] } else { 0.0 }
    $gpuTargetTotMb = $targetDedMb + $targetShrMb

    # Cross-check in-app DXGI (local + nonlocal on target adapter) vs PDH per-LUID (Dedicated + Shared)
    $inAppLocMed = if ($inAppLocalBytes.Count -gt 0) { (Get-Percentile $inAppLocalBytes 50.0) / 1048576.0 } else { $null }
    $inAppNonLocMed = if ($inAppNonLocalBytes.Count -gt 0) { (Get-Percentile $inAppNonLocalBytes 50.0) / 1048576.0 } else { $null }
    $inAppTotMb = if ($null -ne $inAppLocMed -or $null -ne $inAppNonLocMed) {
        $(if ($null -ne $inAppLocMed) { [double]$inAppLocMed } else { 0.0 }) + $(if ($null -ne $inAppNonLocMed) { [double]$inAppNonLocMed } else { 0.0 })
    } else { $null }
    $gpuCrossStatus = "N/A"
    if ($null -ne $inAppTotMb -and $targetLuid -ne "" -and ($gpuProcShrMed.ContainsKey($targetLuid) -or $gpuProcDedMed.ContainsKey($targetLuid))) {
        $diff = [Math]::Abs($inAppTotMb - $gpuTargetTotMb)
        $pct = ($diff / [Math]::Max(1.0, $inAppTotMb)) * 100.0
        $gpuCrossStatus = if ($pct -gt $CrossCheckWarnPct -and $diff -gt 16.0) { "WARN(gpu_counter_mismatch)" } else { "PASS" }
    }

    # Check GPU preference override
    $gpuPrefOverride = $false
    if ($gpuPref -eq "minimum_power" -and $dxgiVendorId -eq "0x10DE") { $gpuPrefOverride = $true }
    if ($gpuPref -eq "high_performance" -and $dxgiVendorId -eq "0x8086") { $gpuPrefOverride = $true }

    # System Memory steady state
    $sysMemRows = Safe-ImportCsv (Join-Path $dir "system-mem.csv")
    $sysAvailList = New-Object System.Collections.Generic.List[double]
    $sysCpuList = New-Object System.Collections.Generic.List[double]
    $sysFreqList = New-Object System.Collections.Generic.List[double]
    foreach ($sm in $sysMemRows) {
        $tv = 0.0; $v = 0.0
        if (-not (Try-ParseDouble ([string]$sm.utc_ms) ([ref]$tv))) { continue }
        if ($tv -lt $steadyCutoff) { continue }
        if (Try-ParseDouble ([string]$sm.avail_bytes) ([ref]$v)) { $sysAvailList.Add($v / 1048576.0) }
        if ($null -ne $sm.PSObject.Properties["sys_cpu_time_pct"] -and (Try-ParseDouble ([string]$sm.sys_cpu_time_pct) ([ref]$v))) { $sysCpuList.Add($v) }
        if ($null -ne $sm.PSObject.Properties["sys_cpu_freq_mhz"] -and (Try-ParseDouble ([string]$sm.sys_cpu_freq_mhz) ([ref]$v))) { $sysFreqList.Add($v) }
    }

    # Linear regression slopes (for S6 or long runs)
    $slopePriv = Compute-LinearSlopePerHour ([double[]]@($natTsSec)) ([double[]]@($natPriv))
    $slopePws = Compute-LinearSlopePerHour ([double[]]@($natTsSec)) ([double[]]@($pwsActiveList))
    $slopeHnd = Compute-LinearSlopePerHour ([double[]]@($natTsSec)) ([double[]]@($natHnd))
    $slopeThr = Compute-LinearSlopePerHour ([double[]]@($natTsSec)) ([double[]]@($natThr))

    # Regions attribution (regions-steady.csv) + Modules (modules-steady.csv)
    $regRows = Safe-ImportCsv (Join-Path $dir "regions-steady.csv")
    $labeledRegions = New-Object System.Collections.Generic.List[object]
    $totalPrivateRegMb = 0.0; $totalImageRegMb = 0.0; $totalMappedRegMb = 0.0
    foreach ($rr in $regRows) {
        $sz = 0.0
        if (-not (Try-ParseDouble ([string]$rr.size_bytes) ([ref]$sz))) { continue }
        if ($rr.kind -like "SUMMARY_*") {
            if ($rr.kind -match "TYPE_20000_") { $totalPrivateRegMb += ($sz / 1048576.0) }
            elseif ($rr.kind -match "TYPE_1000000_") { $totalImageRegMb += ($sz / 1048576.0) }
            elseif ($rr.kind -match "TYPE_40000_") { $totalMappedRegMb += ($sz / 1048576.0) }
        } elseif ($rr.kind -eq "TOP_REGION") {
            $lbl = "heap_or_anon"
            if ($poolTotalBytes -gt 0 -and ([Math]::Abs($sz - $poolTotalBytes) / $poolTotalBytes) -lt 0.03) { $lbl = "decoder_pool" }
            elseif ($slotBytesNom -gt 0 -and ([Math]::Abs($sz - ($slotBytesNom * 4.0)) / ($slotBytesNom * 4.0)) -lt 0.05) { $lbl = "planar_slot_pool" }
            elseif ($slotBytesNom -gt 0 -and ([Math]::Abs($sz - $slotBytesNom) / $slotBytesNom) -lt 0.05) { $lbl = "single_frame_buf" }
            elseif (([string]$rr.type_hex) -eq "0x1000000") { $lbl = "dll_image" }
            $labeledRegions.Add(@{ size_mib = [Math]::Round($sz / 1048576.0, 2); type_hex = $rr.type_hex; protect_hex = $rr.protect_hex; label = $lbl })
        }
    }
    $modRows = Safe-ImportCsv (Join-Path $dir "modules-steady.csv")
    $topMods = New-Object System.Collections.Generic.List[object]
    foreach ($mr in ($modRows | Select-Object -First 8)) {
        $msz = 0.0
        if (Try-ParseDouble ([string]$mr.size_bytes) ([ref]$msz)) {
            $topMods.Add(@{ name = [string]$mr.name; size_mib = [Math]::Round($msz / 1048576.0, 2) })
        }
    }

    return [PSCustomObject]@{
        run_dir = $RunDirInfo.Name
        scenario = $scenario
        label = $label
        clip_id = $clipId
        round = $roundNum
        downscale = $downscale
        zero_copy = $zeroCopy
        gpu_pref = $gpuPref
        decode_req = $decodeReq
        decode_mode = $decodeMode
        target_res = $targetRes
        pool_knob = $poolKnob
        valid = $valid
        invalid_reason = $invReason
        noisy = $runNoisy
        fps = if ($null -ne $publishFps) { [Math]::Round($publishFps, 2) } else { $null }
        cpu_pct = if ($natCpu.Count -gt 0) { [Math]::Round((Get-Mean $natCpu), 3) } else { $null }
        cycles_per_sec = if ($natCyc.Count -gt 0) { [uint64](Get-Percentile $natCyc 50.0) } else { $null }
        pws_mib = if ($pwsActiveList.Count -gt 0) { [Math]::Round((Get-Percentile $pwsActiveList 50.0), 2) } else { $null }
        pws_qws_mib = if ($natQws.Count -gt 0) { [Math]::Round((Get-Percentile $natQws 50.0), 2) } else { $null }
        pws_pv2_mib = if ($natPv2.Count -gt 0) { [Math]::Round((Get-Percentile $natPv2 50.0), 2) } else { $null }
        pws_ex2_mib = if ($natEx2.Count -gt 0) { [Math]::Round((Get-Percentile $natEx2 50.0), 2) } else { $null }
        pws_diff_pct = $pwsMethodDiffPct
        pws_cross_status = $pwsCrossStatus
        private_bytes_mib = if ($natPriv.Count -gt 0) { [Math]::Round((Get-Percentile $natPriv 50.0), 2) } else { $null }
        ws_mib = if ($natWs.Count -gt 0) { [Math]::Round((Get-Percentile $natWs 50.0), 2) } else { $null }
        gpu_pct = [Math]::Round($taskMgrGpuPct, 2)
        gpu_engine = $taskMgrGpuEngine
        gpu_3d_pct = [Math]::Round($(if ($engMedians.ContainsKey("3D")) { $engMedians["3D"] } else { 0.0 }), 2)
        gpu_vdec_pct = [Math]::Round($(if ($engMedians.ContainsKey("VideoDecode")) { $engMedians["VideoDecode"] } else { 0.0 }), 2)
        gpu_vproc_pct = [Math]::Round($(if ($engMedians.ContainsKey("VideoProcessing")) { $engMedians["VideoProcessing"] } else { 0.0 }), 2)
        gpu_ded_mib = [Math]::Round($extDedMb, 2)
        gpu_shr_mib = [Math]::Round($extShrMb, 2)
        gpu_inapp_loc_mib = if ($null -ne $inAppLocMed) { [Math]::Round($inAppLocMed, 2) } else { $null }
        gpu_inapp_nonloc_mib = if ($null -ne $inAppNonLocMed) { [Math]::Round($inAppNonLocMed, 2) } else { $null }
        gpu_inapp_tot_mib = if ($null -ne $inAppTotMb) { [Math]::Round($inAppTotMb, 2) } else { $null }
        gpu_target_tot_mib = [Math]::Round($gpuTargetTotMb, 2)
        gpu_cross_status = $gpuCrossStatus
        gpu_pref_override = $gpuPrefOverride
        dxgi_adapter = $dxgiAdapterName
        dxgi_luid = $targetLuid
        sys_avail_mib = if ($sysAvailList.Count -gt 0) { [Math]::Round((Get-Percentile $sysAvailList 50.0), 2) } else { $null }
        sys_ram_delta_mib = $null
        dwm_cpu_pct = if ($dwmCpu.Count -gt 0) { [Math]::Round((Get-Mean $dwmCpu), 3) } else { $null }
        dwm_cpu_delta_pct = $null
        dwm_mem_mib = if ($dwmPrivWs.Count -gt 0) { [Math]::Round((Get-Percentile $dwmPrivWs 50.0), 2) } else { $null }
        exp_cpu_pct = if ($expCpu.Count -gt 0) { [Math]::Round((Get-Mean $expCpu), 3) } else { $null }
        sampler_cpu_pct = if ($samplerCpuList.Count -gt 0) { [Math]::Round((Get-Percentile $samplerCpuList 50.0), 3) } else { $null }
        sys_cpu_pct = if ($sysCpuList.Count -gt 0) { [Math]::Round((Get-Percentile $sysCpuList 50.0), 2) } else { $null }
        sys_freq_mhz = if ($sysFreqList.Count -gt 0) { [Math]::Round((Get-Percentile $sysFreqList 50.0), 0) } else { $null }
        pres_p50_ms = if ($presIntervalsMs.Count -gt 0) { [Math]::Round((Get-Percentile $presIntervalsMs 50.0), 2) } else { $null }
        pres_p95_ms = if ($presIntervalsMs.Count -gt 0) { [Math]::Round((Get-Percentile $presIntervalsMs 95.0), 2) } else { $null }
        pres_p99_ms = if ($presIntervalsMs.Count -gt 0) { [Math]::Round((Get-Percentile $presIntervalsMs 99.0), 2) } else { $null }
        pres_max_ms = if ($presIntervalsMs.Count -gt 0) { [Math]::Round((($presIntervalsMs | Sort-Object)[-1]), 2) } else { $null }
        pres_gt15x = $gt15
        pres_gt20x = $gt20
        pres_repeat_ratio = if ($presentCalls -gt 0) { [Math]::Round(($presentRepeat / [double]$presentCalls), 4) } else { $null }
        pres_block_p50_us = if ($presentBlockP50s.Count -gt 0) { [Math]::Round((Get-Percentile $presentBlockP50s 50.0), 1) } else { $null }
        pres_block_p99_us = if ($presentBlockP99s.Count -gt 0) { [Math]::Round((Get-Percentile $presentBlockP99s 50.0), 1) } else { $null }
        pause_reason = $pauseReason
        resume_latency_ms = if ($null -ne $resumeLatMs) { [Math]::Round($resumeLatMs, 2) } else { $null }
        init_pool_size = $initPoolSize
        slices_used = $distinctSlices.Count
        max_slices_in_flight = $maxSlicesInFlight
        pool_mib = [Math]::Round($poolTotalBytes / 1048576.0, 2)
        decoder_errors = $decoderErrors
        frames_dropped = $framesDropped
        frames_skipped = $framesSkipped
        get_format_fallbacks = $getFormatFallbacks
        slope_priv_mib_hr = $slopePriv.slope_per_hr
        slope_pws_mib_hr = $slopePws.slope_per_hr
        slope_handles_hr = $slopeHnd.slope_per_hr
        slope_threads_hr = $slopeThr.slope_per_hr
        slope_window_sec = $slopePriv.window_sec
        codec_name = $codecName
        codec_profile = $codecProfile
        reg_priv_mib = [Math]::Round($totalPrivateRegMb, 1)
        reg_img_mib = [Math]::Round($totalImageRegMb, 1)
        labeled_regions = $labeledRegions
        top_modules = $topMods
    }
}

# --- Main Bundle Analyzer ---
function Invoke-BundleAnalysis {
    param([string]$EvDir, [string]$OutTargetDir, [double]$WarmSec, [double]$FpsGateVal)
    $EvAbs = (Resolve-Path -LiteralPath $EvDir).Path
    if ([string]::IsNullOrWhiteSpace($OutTargetDir)) { $OutTargetDir = $EvAbs }
    if (-not (Test-Path -LiteralPath $OutTargetDir)) { New-Item -ItemType Directory -Force -Path $OutTargetDir | Out-Null }
    $OutAbs = (Resolve-Path -LiteralPath $OutTargetDir).Path

    $envPath = Join-Path $EvAbs "env.json"
    $envData = if (Test-Path -LiteralPath $envPath) { Get-Content -LiteralPath $envPath -Raw | ConvertFrom-Json } else { $null }
    $covPath = Join-Path $EvAbs "coverage.json"
    $covData = if (Test-Path -LiteralPath $covPath) { Get-Content -LiteralPath $covPath -Raw | ConvertFrom-Json } else { $null }

    $runDirs = @(Get-ChildItem -LiteralPath $EvAbs -Directory | Where-Object { $_.Name -like "run-*" } | Sort-Object Name)
    $allRuns = New-Object System.Collections.Generic.List[object]
    foreach ($rd in $runDirs) {
        $allRuns.Add((Invoke-AnalyzeSingleRun $rd $WarmSec))
    }

    # Compute idle S0 baselines (system available RAM, DWM CPU/mem, Explorer CPU)
    $idleAvailVals = New-Object System.Collections.Generic.List[double]
    $idleDwmCpuVals = New-Object System.Collections.Generic.List[double]
    $idleDwmMemVals = New-Object System.Collections.Generic.List[double]
    foreach ($r in $allRuns) {
        if ($r.scenario -eq "S0" -and $r.valid) {
            if ($null -ne $r.sys_avail_mib) { $idleAvailVals.Add([double]$r.sys_avail_mib) }
            if ($null -ne $r.dwm_cpu_pct) { $idleDwmCpuVals.Add([double]$r.dwm_cpu_pct) }
            if ($null -ne $r.dwm_mem_mib) { $idleDwmMemVals.Add([double]$r.dwm_mem_mib) }
        }
    }
    $baseAvailMib = if ($idleAvailVals.Count -gt 0) { Get-Percentile $idleAvailVals 50.0 } else { $null }
    $baseDwmCpu = if ($idleDwmCpuVals.Count -gt 0) { Get-Percentile $idleDwmCpuVals 50.0 } else { 0.0 }

    foreach ($r in $allRuns) {
        if ($null -ne $baseAvailMib -and $null -ne $r.sys_avail_mib) {
            $r.sys_ram_delta_mib = [Math]::Round(($baseAvailMib - [double]$r.sys_avail_mib), 2)
        }
        if ($null -ne $r.dwm_cpu_pct) {
            $r.dwm_cpu_delta_pct = [Math]::Round(([double]$r.dwm_cpu_pct - $baseDwmCpu), 3)
        }
    }

    $validRuns = @($allRuns | Where-Object { $_.valid })
    $invalidRuns = @($allRuns | Where-Object { -not $_.valid })

    # Export results.csv (without nested arrays & NEVER including Unaccounted column)
    $csvObjs = New-Object System.Collections.Generic.List[object]
    foreach ($r in $allRuns) {
        $csvObjs.Add([PSCustomObject]@{
            run_dir = $r.run_dir; scenario = $r.scenario; label = $r.label; clip_id = $r.clip_id; round = $r.round
            downscale = $r.downscale; zero_copy = $r.zero_copy; gpu_pref = $r.gpu_pref; decode_mode = $r.decode_mode
            pool_knob = $r.pool_knob; target_res = $r.target_res; valid = $r.valid; invalid_reason = $r.invalid_reason
            noisy = $r.noisy; fps = $r.fps; cpu_pct = $r.cpu_pct; cycles_per_sec = $r.cycles_per_sec
            pws_mib = $r.pws_mib; pws_qws_mib = $r.pws_qws_mib; pws_pv2_mib = $r.pws_pv2_mib; pws_ex2_mib = $r.pws_ex2_mib
            pws_diff_pct = $r.pws_diff_pct; pws_cross_status = $r.pws_cross_status
            private_bytes_mib = $r.private_bytes_mib; ws_mib = $r.ws_mib
            gpu_pct = $r.gpu_pct; gpu_engine = $r.gpu_engine; gpu_3d_pct = $r.gpu_3d_pct; gpu_vdec_pct = $r.gpu_vdec_pct
            gpu_vproc_pct = $r.gpu_vproc_pct; gpu_ded_mib = $r.gpu_ded_mib; gpu_shr_mib = $r.gpu_shr_mib
            gpu_cross_status = $r.gpu_cross_status; gpu_pref_override = $r.gpu_pref_override
            sys_ram_delta_mib = $r.sys_ram_delta_mib; dwm_cpu_delta_pct = $r.dwm_cpu_delta_pct; sampler_cpu_pct = $r.sampler_cpu_pct
            pres_p50_ms = $r.pres_p50_ms; pres_p95_ms = $r.pres_p95_ms; pres_p99_ms = $r.pres_p99_ms; pres_max_ms = $r.pres_max_ms
            pres_gt15x = $r.pres_gt15x; pres_gt20x = $r.pres_gt20x; pres_repeat_ratio = $r.pres_repeat_ratio
            init_pool_size = $r.init_pool_size; slices_used = $r.slices_used; max_slices_in_flight = $r.max_slices_in_flight
            pool_mib = $r.pool_mib; decoder_errors = $r.decoder_errors; frames_dropped = $r.frames_dropped
            frames_skipped = $r.frames_skipped; get_format_fallbacks = $r.get_format_fallbacks
            slope_priv_mib_hr = $r.slope_priv_mib_hr; slope_pws_mib_hr = $r.slope_pws_mib_hr; pause_reason = $r.pause_reason; resume_latency_ms = $r.resume_latency_ms
        })
    }
    $csvOutPath = Join-Path $OutAbs "results.csv"
    $csvObjs | Export-Csv -LiteralPath $csvOutPath -NoTypeInformation -Encoding ASCII

    $jsonOutPath = Join-Path $OutAbs "results.json"
    Write-JsonAscii @{ schema = 2; generated_utc = [DateTimeOffset]::UtcNow.ToString("o"); idle_avail_mib = $baseAvailMib; runs = $allRuns.ToArray() } $jsonOutPath 6

    if (-not (Test-Path -LiteralPath (Join-Path $OutAbs "coverage.json"))) {
        $covOut = @{ status = "inferred_from_runs"; total_runs = $allRuns.Count; valid_runs = $validRuns.Count }
        Write-JsonAscii $covOut (Join-Path $OutAbs "coverage.json") 4
    }

    # --- Group S2a/S2b for User-Visible & Pareto Tables ---
    $md = New-Object System.Collections.Generic.List[string]
    $md.Add("# Nativis Windows Evidence Suite Report")
    $md.Add("")
    $md.Add(("Generated: {0} | Total Runs: {1} | Valid: {2} | Excluded: {3}" -f [DateTimeOffset]::UtcNow.ToString("o"), $allRuns.Count, $validRuns.Count, $invalidRuns.Count))
    $md.Add("")

    # Section 1: Validity + Environment + Coverage
    $md.Add("## 1. Validity, Environment & Coverage")
    if ($null -ne $envData) {
        $md.Add(("- **Simulated**: {0} | **Admin**: {1} | **Logical CPUs**: {2} | **HAGS**: {3} | **Power Scheme**: {4}" -f $envData.simulated, $envData.is_admin, $envData.logical_processors, $envData.hags, $envData.power_scheme))
        $adpStr = (@($envData.adapters | ForEach-Object { $_.Name }) -join "; ")
        $md.Add(("- **Adapters**: {0}" -f $adpStr))
    } else {
        $md.Add("- `env.json` not found.")
    }
    if ($null -ne $covData) {
        $md.Add("- **Coverage**:")
        foreach ($prop in $covData.PSObject.Properties) {
            $md.Add(("  - `{0}`: {1}" -f $prop.Name, $prop.Value))
        }
    }
    $md.Add("")

    # Section 2: Excluded Runs
    $md.Add("## 2. Excluded Runs")
    if ($invalidRuns.Count -eq 0) {
        $md.Add("None (all runs passed self-validation).")
    } else {
        $md.Add("| Run Dir | Scenario | Label | Reason |")
        $md.Add("|---|---|---|---|")
        foreach ($ir in $invalidRuns) {
            $md.Add(("| {0} | {1} | {2} | {3} |" -f $ir.run_dir, $ir.scenario, $ir.label, $ir.invalid_reason))
        }
    }
    $md.Add("")

    # Section 3: User-visible table per config (S2a/S1/S2b)
    $md.Add("## 3. User-Visible Table per Config (median [min-max])")
    $md.Add("| Scenario | Config | N | CPU % | Cycles/s | PWS (MiB) | GPU % (Eng) | GPU Ded/Shr (MiB) | Sys RAM Delta (MiB) | DWM CPU Delta | FPS | Skipped | Noisy |")
    $md.Add("|---|---|---|---|---|---|---|---|---|---|---|---|---|")
    $groups = $validRuns | Group-Object { "{0}|{1}|{2}" -f $_.scenario, $_.clip_id, $_.label }
    foreach ($g in ($groups | Sort-Object Name)) {
        $rows = @($g.Group)
        $r0 = $rows[0]
        $cpus = @($rows | Where-Object { $null -ne $_.cpu_pct } | ForEach-Object { [double]$_.cpu_pct })
        $cycs = @($rows | Where-Object { $null -ne $_.cycles_per_sec } | ForEach-Object { [double]$_.cycles_per_sec })
        $pwss = @($rows | Where-Object { $null -ne $_.pws_mib } | ForEach-Object { [double]$_.pws_mib })
        $gpus = @($rows | ForEach-Object { [double]$_.gpu_pct })
        $srams = @($rows | Where-Object { $null -ne $_.sys_ram_delta_mib } | ForEach-Object { [double]$_.sys_ram_delta_mib })
        $dwms = @($rows | Where-Object { $null -ne $_.dwm_cpu_delta_pct } | ForEach-Object { [double]$_.dwm_cpu_delta_pct })
        $fpss = @($rows | Where-Object { $null -ne $_.fps } | ForEach-Object { [double]$_.fps })
        $noisyCnt = @($rows | Where-Object { $_.noisy }).Count
        $skipMax = ($rows | ForEach-Object { [int]$_.frames_skipped } | Measure-Object -Maximum).Maximum
        $dedMed = Get-Percentile @($rows | ForEach-Object { [double]$_.gpu_ded_mib }) 50.0
        $shrMed = Get-Percentile @($rows | ForEach-Object { [double]$_.gpu_shr_mib }) 50.0
        $md.Add(("| {0} | {1} ({2}) | {3} | {4} | {5} | {6} | {7} ({8}) | {9:N0}/{10:N0} | {11} | {12} | {13} | {14} | {15} |" -f `
            $r0.scenario, $r0.label, $r0.clip_id, $rows.Count,
            (Format-MedianMinMax $cpus "N2"),
            (Format-MedianMinMax $cycs "N0"),
            (Format-MedianMinMax $pwss "N1"),
            (Format-MedianMinMax $gpus "N1"), $r0.gpu_engine,
            $dedMed, $shrMed,
            (Format-MedianMinMax $srams "N1"),
            (Format-MedianMinMax $dwms "N2"),
            (Format-MedianMinMax $fpss "N1"),
            $skipMax, $noisyCnt))
    }
    $md.Add("")

    # Section 4: Pareto / Dominance Ladder (S2a/S2b)
    $md.Add("## 4. Pareto / Dominance Table & Fallback Ladder per Clip")
    $clipGroups = ($validRuns | Where-Object { $_.scenario -in @("S2a", "S2b") }) | Group-Object clip_id
    foreach ($cg in ($clipGroups | Sort-Object Name)) {
        $md.Add(("### Clip: {0}" -f $cg.Name))
        $cfgGroups = $cg.Group | Group-Object { "{0}|zc{1}|ds-{2}|gp-{3}" -f $_.decode_mode, $_.zero_copy, $_.downscale, $_.gpu_pref }
        $cands = New-Object System.Collections.Generic.List[object]
        foreach ($cfgG in $cfgGroups) {
            $rows = @($cfgG.Group)
            $fpsMed = Get-Percentile @($rows | Where-Object { $null -ne $_.fps } | ForEach-Object { [double]$_.fps }) 50.0
            $cpuMed = Get-Percentile @($rows | Where-Object { $null -ne $_.cpu_pct } | ForEach-Object { [double]$_.cpu_pct }) 50.0
            $ramVals = @($rows | Where-Object { $null -ne $_.sys_ram_delta_mib } | ForEach-Object { [double]$_.sys_ram_delta_mib })
            if ($ramVals.Count -eq 0) { $ramVals = @($rows | Where-Object { $null -ne $_.private_bytes_mib } | ForEach-Object { [double]$_.private_bytes_mib }) }
            $ramMed = Get-Percentile $ramVals 50.0
            $gpuMed = Get-Percentile @($rows | ForEach-Object { [double]$_.gpu_pct }) 50.0
            $cands.Add([PSCustomObject]@{
                cfg = $cfgG.Name; n = $rows.Count; fps = $fpsMed; cpu = $cpuMed; ram = $ramMed; gpu = $gpuMed
                passes_fps = ($null -ne $fpsMed -and $fpsMed -ge $FpsGateVal)
                dominated_by = ""; rank_label = ""
            })
        }
        $passing = @($cands | Where-Object { $_.passes_fps })
        for ($i = 0; $i -lt $passing.Count; $i++) {
            $b = $passing[$i]
            for ($j = 0; $j -lt $passing.Count; $j++) {
                if ($i -eq $j) { continue }
                $a = $passing[$j]
                if ($a.cpu -le $b.cpu -and $a.ram -le $b.ram -and $a.gpu -le $b.gpu -and ($a.cpu -lt $b.cpu -or $a.ram -lt $b.ram -or $a.gpu -lt $b.gpu)) {
                    $b.dominated_by = $a.cfg
                    break
                }
            }
        }
        $nonDom = @($passing | Where-Object { $_.dominated_by -eq "" } | Sort-Object { $_.ram + ($_.cpu * 20.0) + ($_.gpu * 5.0) })
        if ($nonDom.Count -gt 0) { $nonDom[0].rank_label = "candidate_best" }
        $rung = 1
        foreach ($nd in $nonDom) {
            if ($nd.rank_label -eq "") { $nd.rank_label = ("fallback_rung_" + $rung) }
            $rung++
        }
        $md.Add("| Config | N | CPU % | SysRAM/Commit (MiB) | GPU % | FPS | Pareto Status | Dominated By / Role |")
        $md.Add("|---|---|---|---|---|---|---|---|")
        foreach ($c in ($cands | Sort-Object ram)) {
            $st = if (-not $c.passes_fps) { "FAIL_FPS" } elseif ($c.dominated_by -eq "") { "NON_DOMINATED" } else { "DOMINATED" }
            $role = if ($c.rank_label -ne "") { $c.rank_label } else { $c.dominated_by }
            $md.Add(("| {0} | {1} | {2} | {3} | {4} | {5} | {6} | {7} |" -f $c.cfg, $c.n, (Format-NumOrNa $c.cpu "N2"), (Format-NumOrNa $c.ram "N1"), (Format-NumOrNa $c.gpu "N1"), (Format-NumOrNa $c.fps "N1"), $st, $role))
        }
        $md.Add("")
    }

    # Section 5: Baseline Decomposition (Idle vs Static vs Video)
    $md.Add("## 5. Baseline Decomposition (Idle vs Static vs Video)")
    $s0Runs = @($validRuns | Where-Object { $_.scenario -eq "S0" })
    $s1Runs = @($validRuns | Where-Object { $_.scenario -eq "S1" })
    $s2Runs = @($validRuns | Where-Object { $_.scenario -eq "S2a" })
    $md.Add(("- **S0 Idle Sys Avail**: {0} MiB | DWM CPU: {1}%" -f (Format-NumOrNa $baseAvailMib "N1"), (Format-NumOrNa $baseDwmCpu "N2")))
    $s1Pws = Get-Percentile @($s1Runs | Where-Object { $null -ne $_.pws_mib } | ForEach-Object { [double]$_.pws_mib }) 50.0
    $s1Cpu = Get-Percentile @($s1Runs | Where-Object { $null -ne $_.cpu_pct } | ForEach-Object { [double]$_.cpu_pct }) 50.0
    $md.Add(("- **S1 Static Image (fixed engine cost)**: CPU {0}% | PWS {1} MiB" -f (Format-NumOrNa $s1Cpu "N2"), (Format-NumOrNa $s1Pws "N1")))
    $s2Pws = Get-Percentile @($s2Runs | Where-Object { $null -ne $_.pws_mib } | ForEach-Object { [double]$_.pws_mib }) 50.0
    $s2Cpu = Get-Percentile @($s2Runs | Where-Object { $null -ne $_.cpu_pct } | ForEach-Object { [double]$_.cpu_pct }) 50.0
    $md.Add(("- **S2a Video (median across configs)**: CPU {0}% | PWS {1} MiB" -f (Format-NumOrNa $s2Cpu "N2"), (Format-NumOrNa $s2Pws "N1")))
    $md.Add("")

    # Section 6: Hidden / Paused States (S3)
    $md.Add("## 6. Hidden / Paused States (S3)")
    $s3Runs = @($validRuns | Where-Object { $_.scenario -eq "S3" })
    if ($s3Runs.Count -eq 0) {
        $md.Add("No valid S3 runs in bundle.")
    } else {
        $md.Add("| Label | Pause Reason | CPU % | PWS (MiB) | Commit (MiB) | GPU % | Resume Latency (ms) |")
        $md.Add("|---|---|---|---|---|---|---|")
        foreach ($r in $s3Runs) {
            $md.Add(("| {0} | {1} | {2} | {3} | {4} | {5} | {6} |" -f $r.label, $r.pause_reason, (Format-NumOrNa $r.cpu_pct "N2"), (Format-NumOrNa $r.pws_mib "N1"), (Format-NumOrNa $r.private_bytes_mib "N1"), (Format-NumOrNa $r.gpu_pct "N1"), (Format-NumOrNa $r.resume_latency_ms "N1")))
        }
    }
    $md.Add("")

    # Section 7: Presentation & Cadence Table (M4)
    $md.Add("## 7. Presentation & Cadence Table (M4)")
    $md.Add("| Scenario | Config | Adapter | FPS | p50 (ms) | p95 (ms) | p99 (ms) | Max (ms) | >1.5x | >2.0x | Repeat Ratio | Present Block p50/p99 (us) |")
    $md.Add("|---|---|---|---|---|---|---|---|---|---|---|---|")
    foreach ($r in ($validRuns | Where-Object { $null -ne $_.pres_p50_ms })) {
        $md.Add(("| {0} | {1} | {2} | {3} | {4} | {5} | {6} | {7} | {8} | {9} | {10} | {11}/{12} |" -f `
            $r.scenario, $r.label, $r.dxgi_adapter, (Format-NumOrNa $r.fps "N1"),
            (Format-NumOrNa $r.pres_p50_ms "N2"), (Format-NumOrNa $r.pres_p95_ms "N2"), (Format-NumOrNa $r.pres_p99_ms "N2"), (Format-NumOrNa $r.pres_max_ms "N2"),
            $r.pres_gt15x, $r.pres_gt20x, (Format-NumOrNa $r.pres_repeat_ratio "N3"),
            (Format-NumOrNa $r.pres_block_p50_us "N0"), (Format-NumOrNa $r.pres_block_p99_us "N0")))
    }
    $md.Add("")

    # Section 8: Decoder Pool & Pool Sweep Table (S8)
    $md.Add("## 8. Decoder Pool & Pool Sweep Table")
    $md.Add("| Scenario | Config | Pool Size | Slices Used | Max In-Flight | Pool (MiB) | PWS (MiB) | Commit (MiB) | Dec Errors | Skipped | FPS |")
    $md.Add("|---|---|---|---|---|---|---|---|---|---|---|")
    foreach ($r in ($validRuns | Where-Object { $_.init_pool_size -gt 0 -or $_.scenario -eq "S8" })) {
        $md.Add(("| {0} | {1} | {2} | {3} | {4} | {5} | {6} | {7} | {8} | {9} | {10} |" -f `
            $r.scenario, $r.label, $r.init_pool_size, $r.slices_used, $r.max_slices_in_flight, (Format-NumOrNa $r.pool_mib "N1"),
            (Format-NumOrNa $r.pws_mib "N1"), (Format-NumOrNa $r.private_bytes_mib "N1"), $r.decoder_errors, $r.frames_skipped, (Format-NumOrNa $r.fps "N1")))
    }
    $md.Add("")

    # Section 9: Memory Attribution Table
    $md.Add("## 9. Memory Attribution Table (Labelled Regions & Image Modules)")
    $repRun = @($validRuns | Where-Object { $_.labeled_regions.Count -gt 0 } | Select-Object -First 1)
    if ($repRun.Count -eq 0) {
        $md.Add("No region/module snapshots found.")
    } else {
        $rr0 = $repRun[0]
        $md.Add(("Sample run: `{0}` | MEM_PRIVATE={1:N1} MiB | MEM_IMAGE={2:N1} MiB" -f $rr0.run_dir, $rr0.reg_priv_mib, $rr0.reg_img_mib))
        $md.Add("")
        $md.Add("| Region Label | Type | Protect | Size (MiB) |")
        $md.Add("|---|---|---|---|")
        foreach ($reg in ($rr0.labeled_regions | Select-Object -First 15)) {
            $md.Add(("| {0} | {1} | {2} | {3:N2} |" -f $reg.label, $reg.type_hex, $reg.protect_hex, $reg.size_mib))
        }
        if ($rr0.top_modules.Count -gt 0) {
            $md.Add("")
            $md.Add("| Top Image Module | Image Size (MiB) |")
            $md.Add("|---|---|")
            foreach ($mod in $rr0.top_modules) {
                $md.Add(("| {0} | {1:N2} |" -f $mod.name, $mod.size_mib))
            }
        }
    }
    $md.Add("")

    # Section 10: Long-Run Slopes (S6)
    $md.Add("## 10. Long-Run Linear-Fit Slopes")
    $s6Runs = @($validRuns | Where-Object { $_.scenario -eq "S6" })
    if ($s6Runs.Count -eq 0) {
        $md.Add("No S6 long-run scenarios in bundle.")
    } else {
        $md.Add("| Config | Fit Window (s) | Commit Slope (MiB/hr) | PWS Slope (MiB/hr) | Handles/hr | Threads/hr |")
        $md.Add("|---|---|---|---|---|---|")
        foreach ($r in $s6Runs) {
            $md.Add(("| {0} | {1} | {2} | {3} | {4} | {5} |" -f $r.label, $r.slope_window_sec, (Format-NumOrNa $r.slope_priv_mib_hr "N2"), (Format-NumOrNa $r.slope_pws_mib_hr "N2"), (Format-NumOrNa $r.slope_handles_hr "N1"), (Format-NumOrNa $r.slope_threads_hr "N1")))
        }
    }
    $md.Add("")

    # Section 11: Codec / Resolution / FPS Matrix (S2b)
    $md.Add("## 11. Codec / Resolution / FPS Matrix (S2b)")
    $s2bRuns = @($validRuns | Where-Object { $_.scenario -eq "S2b" })
    if ($s2bRuns.Count -eq 0) {
        $md.Add("No S2b runs in bundle.")
    } else {
        $md.Add("| Clip | Config | Decode Mode | CPU % | PWS (MiB) | GPU % | FPS |")
        $md.Add("|---|---|---|---|---|---|---|")
        foreach ($r in $s2bRuns) {
            $md.Add(("| {0} | {1} | {2} | {3} | {4} | {5} | {6} |" -f $r.clip_id, $r.label, $r.decode_mode, (Format-NumOrNa $r.cpu_pct "N2"), (Format-NumOrNa $r.pws_mib "N1"), (Format-NumOrNa $r.gpu_pct "N1"), (Format-NumOrNa $r.fps "N1")))
        }
    }
    $md.Add("")

    # Section 12: Software-Fallback Table (S4)
    $md.Add("## 12. Software-Fallback Table (S4)")
    $s4Runs = @($validRuns | Where-Object { $_.scenario -eq "S4" })
    if ($s4Runs.Count -eq 0) {
        $md.Add("No S4 software-decode runs in bundle.")
    } else {
        $md.Add("| Clip | Config | CPU % | PWS (MiB) | Commit (MiB) | FPS | Skipped |")
        $md.Add("|---|---|---|---|---|---|---|")
        foreach ($r in $s4Runs) {
            $md.Add(("| {0} | {1} | {2} | {3} | {4} | {5} | {6} |" -f $r.clip_id, $r.label, (Format-NumOrNa $r.cpu_pct "N2"), (Format-NumOrNa $r.pws_mib "N1"), (Format-NumOrNa $r.private_bytes_mib "N1"), (Format-NumOrNa $r.fps "N1"), $r.frames_skipped))
        }
    }
    $md.Add("")

    # Section 13: Reference-Engine & Task-Manager Cross-Check (S9/S10)
    $md.Add("## 13. Reference-Engine & Task-Manager Cross-Check")
    $tmFiles = @(Get-ChildItem -LiteralPath $EvAbs -Recurse -Filter "taskmgr-manual.json" -ErrorAction SilentlyContinue)
    if ($tmFiles.Count -eq 0) {
        $md.Add("- Task Manager manual cross-check: Not recorded (run `-TaskManagerCheck`).")
    } else {
        foreach ($tf in $tmFiles) {
            $tm = Get-Content -LiteralPath $tf.FullName -Raw | ConvertFrom-Json
            $md.Add(("- Manual TaskMgr ({0}): CPU={1}% Mem={2}MB GPU={3}% ({4}) Ded={5}MB Shr={6}MB" -f $tf.Directory.Name, $tm.cpu_pct, $tm.memory_mb, $tm.gpu_pct, $tm.gpu_engine, $tm.gpu_ded_mb, $tm.gpu_shr_mb))
        }
    }
    $md.Add("")

    # Section 14: Counter Cross-Checks
    $md.Add("## 14. Counter Cross-Checks")
    $md.Add("| Run Dir | PWS Diff % | PWS Status | GPU In-App (Loc+NonLoc) vs Target PDH (Ded+Shr) (MiB) | GPU Status | GPU Pref Override |")
    $md.Add("|---|---|---|---|---|---|")
    foreach ($r in $validRuns) {
        $md.Add(("| {0} | {1} | {2} | {3} vs {4} | {5} | {6} |" -f `
            $r.run_dir, (Format-NumOrNa $r.pws_diff_pct "N2"), $r.pws_cross_status,
            (Format-NumOrNa $r.gpu_inapp_tot_mib "N1"), (Format-NumOrNa $r.gpu_target_tot_mib "N1"), $r.gpu_cross_status, $r.gpu_pref_override))
    }
    $md.Add("")

    $sumPath = Join-Path $OutAbs "summary.md"
    Set-Content -LiteralPath $sumPath -Value $md -Encoding ASCII

    return @{
        summary_md = $sumPath
        results_csv = $csvOutPath
        results_json = $jsonOutPath
        all_runs = $allRuns.ToArray()
        valid_runs = $validRuns
        invalid_runs = $invalidRuns
    }
}

# --- Synthetic Fixture Generator + SelfTest (Section 9.2: >= 24 runs) ---
if ($SelfTest.IsPresent) {
    Write-Host "=== Nativis win-suite-analyze.ps1 SelfTest (>= 24 synthetic runs) ==="
    $tmpRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("nativis-analyze-selftest-" + $PID)
    if (Test-Path -LiteralPath $tmpRoot) { Remove-Item -LiteralPath $tmpRoot -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $tmpRoot | Out-Null

    try {
        Write-JsonAscii @{
            schema = 2; simulated = $true; is_admin = $false; logical_processors = 16; hags = "HwSchMode=2"; power_scheme = "Balanced"
            adapters = @(@{ Name = "Intel UHD Graphics" }, @{ Name = "NVIDIA RTX 4050" })
        } (Join-Path $tmpRoot "env.json") 4
        Write-JsonAscii @{ cpu_proc_times = "captured"; pws_qws_walk = "captured"; gpu_engine = "captured" } (Join-Path $tmpRoot "coverage.json") 3

        $makeSynthRun = {
            param([int]$idx, [string]$sc, [string]$lbl, [string]$ds, [string]$zc, [string]$gp, [string]$dec, [double]$cpu, [double]$pwsMb, [double]$gpu, [double]$sysDelta, [double]$fps, [bool]$validFlag, [string]$invR, [bool]$isNoisy, [double]$leakMbHr, [bool]$mismatchGpu, [int]$poolSz)
            $rName = ("run-{0:D3}_{1}_{2}" -f $idx, $sc, ($lbl -replace '[^A-Za-z0-9._-]', '_'))
            $rDir = Join-Path $tmpRoot $rName
            New-Item -ItemType Directory -Force -Path $rDir | Out-Null
            Write-JsonAscii @{
                run_dir = $rName; scenario = $sc; label = $lbl; clip_id = "video4k"; round = (($idx % 3) + 1)
                downscale = $ds; zero_copy = $zc; gpu_pref = $gp; decode = $dec; pool_size = $(if ($poolSz -gt 0) { [string]$poolSz } else { "" })
                warmup_sec = 0; duration_sec = 30; valid = $validFlag; invalid_reason = $invR
            } (Join-Path $rDir "run-meta.json") 4

            $baseT = 1700000000000
            $sRows = New-Object System.Collections.Generic.List[string]
            $sRows.Add("utc_ms,qpc_ticks,proc_role,pid,working_set_bytes,private_bytes,private_ws_ex2_bytes,private_ws_qws_bytes,private_ws_pv2_bytes,cpu_pct,cycles_per_sec,threads,handles,gdi_objs,user_objs,sampler_cpu_pct,noisy,top_noise")
            $gEng = New-Object System.Collections.Generic.List[string]
            $gEng.Add("utc_ms,pid,luid,phys,eng,engtype,util_pct")
            $gProc = New-Object System.Collections.Generic.List[string]
            $gProc.Add("utc_ms,pid,luid,phys,kind,bytes")
            $sysR = New-Object System.Collections.Generic.List[string]
            $sysR.Add("utc_ms,avail_bytes,committed_bytes,cache_bytes,standby_core_bytes,standby_normal_bytes,standby_reserve_bytes,modified_bytes,free_zero_bytes,sys_cpu_util_pct,sys_cpu_time_pct,sys_cpu_perf_pct,sys_cpu_freq_mhz")

            $steps = if ($sc -eq "S6") { 20 } else { 8 }
            $dtMs = if ($sc -eq "S6") { 60000 } else { 1000 }
            for ($s = 0; $s -lt $steps; $s++) {
                $t = $baseT + ($s * $dtMs)
                $extraMb = ($leakMbHr * (($s * $dtMs) / 3600000.0))
                $pwsB = [int64](($pwsMb + $extraMb) * 1048576.0)
                $privB = [int64](($pwsMb + 350.0 + $extraMb) * 1048576.0)
                if ($sc -ne "S0") {
                    $sRows.Add(("{0},{1},nativis,4242,{2},{3},{4},{4},{4},{5},30000000,14,400,10,15,0.1,{6},dwm:0.5" -f $t, ($s * 10000000), ($pwsB + 20000000), $privB, $pwsB, $cpu, $(if ($isNoisy) { 1 } else { 0 })))
                    $gEng.Add(("{0},4242,0x00000000_0x00012345,0,0,3D,{1}" -f $t, $gpu))
                    $gProc.Add(("{0},4242,0x00000000_0x00012345,0,Shared,314572800" -f $t))
                    $gProc.Add(("{0},4242,0x00000000_0x00012345,0,Dedicated,16777216" -f $t))
                }
                $sRows.Add(("{0},{1},dwm,500,80000000,70000000,65000000,65000000,65000000,0.8,10000000,8,800,40,20,0.1,0,dwm:0.8" -f $t, ($s * 10000000)))
                $availB = [int64]((10000.0 - $sysDelta) * 1048576.0)
                $sysR.Add(("{0},{1},5000000000,400000000,100000000,1000000000,200000000,20000000,1000000000,5.0,4.5,110.0,3200" -f $t, $availB))
            }
            Set-Content -LiteralPath (Join-Path $rDir "sampler.csv") -Value $sRows -Encoding ASCII
            Set-Content -LiteralPath (Join-Path $rDir "gpu-engine.csv") -Value $gEng -Encoding ASCII
            Set-Content -LiteralPath (Join-Path $rDir "gpu-proc-mem.csv") -Value $gProc -Encoding ASCII
            Set-Content -LiteralPath (Join-Path $rDir "system-mem.csv") -Value $sysR -Encoding ASCII

            if ($sc -ne "S0") {
                $tr = New-Object System.Collections.Generic.List[string]
                $tr.Add("# counter_freq_hz=10000000")
                $tr.Add("# dxgi_adapter name=Intel_UHD vendor_id=0x8086 device_id=0xA7A0 luid=0x0000000000012345")
                $tr.Add(("# stream_meta decode_mode={0} codec_name=hevc profile=Main fps={1} decoder_initial_pool_size={2}" -f $dec, $fps, $(if ($poolSz -gt 0) { $poolSz } else { 20 })))
                $tr.Add("# present_stats t=10000000 monitor=0 calls=30 new=30 repeat=0 block_us_p50=120 block_us_p99=800 sync_interval=1")
                $tr.Add("frame_idx,pts_us,resource_id,t_decode_done_ticks,t_transfer_done_ticks,t_submit_ticks,t_present_ticks,t_release_ticks,decoder_slice_idx,decoder_slice_bytes,decoder_pool_bytes,transfer_buf_bytes,slot_idx,slot_hit,slot_strong_count,slot_bytes,pool_total_bytes,sink_upload_bytes,renderer_live_bytes,live_frames,accounted_live_bytes,os_working_set_bytes,os_private_bytes,os_private_ws_bytes,gpu_local_bytes,gpu_nonlocal_bytes")
                $safeFps = if ($fps -gt 0.1) { $fps } else { 30.0 }
                $tickStep = [int64](10000000.0 / $safeFps)
                $inAppNonLoc = if ($mismatchGpu) { 99000000 } else { 314572800 }
                $pSizeBytes = $(if ($poolSz -gt 0) { $poolSz } else { 20 }) * 12533760
                for ($fi = 0; $fi -lt 30; $fi++) {
                    $tp = 1000000 + ($fi * $tickStep)
                    $tr.Add(("{0},{1},{2},{3},{4},{5},{6},{7},{8},12533760,{9},3110400,0,1,1,3110400,12441600,3110400,24000000,1,28000000,190000000,520000000,,16777216,{10}" -f $fi, ($fi * 33333), ($fi + 1), ($tp - 20000), ($tp - 10000), ($tp - 5000), $tp, ($tp + 20000), ($fi % 6), $pSizeBytes, $inAppNonLoc))
                }
                if ($sc -eq "S3") {
                    $tr.Add("# throttler event=pause reason=DesktopOccluded t=20000000")
                    $tr.Add("# throttler event=resume reason=None t=120000000")
                    $tr.Add("# first_present_after_resume t=120250000")
                }
                Set-Content -LiteralPath (Join-Path $rDir "trace-frames.csv") -Value $tr -Encoding ASCII
                Set-Content -LiteralPath (Join-Path $rDir "regions-steady.csv") -Value @(
                    "kind,base_addr_hex,size_bytes,state_hex,type_hex,protect_hex",
                    "SUMMARY_TYPE_20000_PROT_4,0x0,320000000,0x1000,0x20000,0x4",
                    ("TOP_REGION,0x10000000,{0},0x1000,0x20000,0x4" -f $pSizeBytes)
                ) -Encoding ASCII
                Set-Content -LiteralPath (Join-Path $rDir "modules-steady.csv") -Value @("name,size_bytes,path", "avcodec-63.dll,120000000,C:\sim\avcodec-63.dll") -Encoding ASCII
            }
        }

        $idx = 0
        # 1. S0 idle
        $idx++; & $makeSynthRun $idx "S0" "idle" "off" "0" "minimum_power" "none" 0.0 0.0 0.0 0.0 30.0 $true "" $false 0.0 $false 0
        # 2. S1 static
        $idx++; & $makeSynthRun $idx "S1" "static" "off" "0" "minimum_power" "image" 0.2 55.0 1.2 120.0 30.0 $true "" $false 0.0 $false 0
        # 3-11. S2a Pareto winner: gpu downscale (3 repeats)
        for ($r = 1; $r -le 3; $r++) { $idx++; & $makeSynthRun $idx "S2a" "main_zc0_ds-gpu" "gpu" "0" "minimum_power" "d3d11va+cpu_readback" 1.2 165.0 6.5 520.0 30.0 $true "" $false 0.0 $false 20 }
        # 12-14. S2a Dominated: off downscale (3 repeats)
        for ($r = 1; $r -le 3; $r++) { $idx++; & $makeSynthRun $idx "S2a" "main_zc0_ds-off" "off" "0" "minimum_power" "d3d11va+cpu_readback" 2.4 245.0 11.0 640.0 30.0 $true "" $false 0.0 $false 20 }
        # 15-17. S2a Dominated: cpu downscale (3 repeats)
        for ($r = 1; $r -le 3; $r++) { $idx++; & $makeSynthRun $idx "S2a" "main_zc0_ds-cpu" "cpu" "0" "minimum_power" "d3d11va+cpu_readback" 3.8 185.0 7.0 540.0 30.0 $true "" $false 0.0 $false 20 }
        # 18-20. S2a Zero-copy (different tradeoff: lower CPU, higher PWS/RAM or equal)
        for ($r = 1; $r -le 3; $r++) { $idx++; & $makeSynthRun $idx "S2a" "main_zc1_ds-off" "off" "1" "minimum_power" "d3d11va+zero_copy" 0.9 470.0 9.0 560.0 30.0 $true "" $false 0.0 $false 23 }
        # 19. S3 paused
        $idx++; & $makeSynthRun $idx "S3" "pause_virtual_screen" "gpu" "0" "minimum_power" "d3d11va+cpu_readback" 0.01 40.0 0.0 420.0 30.0 $true "" $false 0.0 $false 20
        # 20. S4 software fallback
        $idx++; & $makeSynthRun $idx "S4" "sw_fallback" "off" "0" "minimum_power" "software" 26.0 380.0 2.0 720.0 30.0 $true "" $false 0.0 $false 0
        # 21. S6 long run with +60.0 MiB/hr leak
        $idx++; & $makeSynthRun $idx "S6" "long_leak_test" "gpu" "0" "minimum_power" "d3d11va+cpu_readback" 1.2 165.0 6.5 520.0 30.0 $true "" $false 60.0 $false 20
        # 22-25. S8 pool sweep + S2b 1080p60
        $idx++; & $makeSynthRun $idx "S8" "pool_12" "gpu" "0" "minimum_power" "d3d11va+cpu_readback" 1.2 158.0 6.2 460.0 30.0 $true "" $false 0.0 $false 12
        $idx++; & $makeSynthRun $idx "S8" "pool_8" "gpu" "0" "minimum_power" "d3d11va+cpu_readback" 1.2 150.0 6.0 410.0 30.0 $true "" $false 0.0 $false 8
        $idx++; & $makeSynthRun $idx "S8" "pool_6" "gpu" "0" "minimum_power" "d3d11va+cpu_readback" 1.3 142.0 6.1 390.0 30.0 $true "" $false 0.0 $false 6
        $idx++; & $makeSynthRun $idx "S2b" "h264_1080p60_zc0_ds-gpu" "gpu" "0" "minimum_power" "d3d11va+cpu_readback" 1.4 130.0 5.5 340.0 60.0 $true "" $false 0.0 $false 20
        $idx++; & $makeSynthRun $idx "S2b" "h264_1080p60_zc0_ds-off" "off" "0" "minimum_power" "d3d11va+cpu_readback" 1.9 145.0 6.0 360.0 60.0 $true "" $false 0.0 $false 20
        # 26. Noisy run + GPU counter mismatch
        $idx++; & $makeSynthRun $idx "S2a" "main_noisy_mismatch" "cpu" "0" "minimum_power" "d3d11va+cpu_readback" 4.0 190.0 8.0 550.0 30.0 $true "" $true 0.0 $true 20
        # 27. Invalid IPC handoff run
        $idx++; & $makeSynthRun $idx "S2a" "main_invalid_handoff" "gpu" "0" "minimum_power" "d3d11va+cpu_readback" 0.1 10.0 0.0 10.0 0.0 $false "ipc_handoff_to_existing_daemon" $false 0.0 $false 0

        $res = Invoke-BundleAnalysis $tmpRoot $tmpRoot 0.0 29.5
        if ($res.all_runs.Count -lt 24) { throw ("Expected >= 24 synthetic runs, got " + $res.all_runs.Count) }
        if ($res.invalid_runs.Count -ne 1 -or $res.invalid_runs[0].invalid_reason -ne "ipc_handoff_to_existing_daemon") {
            throw "Invalid run exclusion check failed"
        }
        $s6Found = @($res.valid_runs | Where-Object { $_.scenario -eq "S6" })
        if ($s6Found.Count -ne 1 -or [Math]::Abs($s6Found[0].slope_priv_mib_hr - 60.0) -gt 2.0) {
            throw ("Expected S6 slope ~60.0 MiB/hr, got " + $s6Found[0].slope_priv_mib_hr)
        }
        $mismatchFound = @($res.valid_runs | Where-Object { $_.gpu_cross_status -like "WARN*" })
        if ($mismatchFound.Count -lt 1) { throw "GPU counter mismatch cross-check failed to warn" }
        $sumText = Get-Content -LiteralPath $res.summary_md -Raw
        if (-not ($sumText -match "candidate_best")) { throw "Pareto ladder missing candidate_best" }
        if (-not ($sumText -match "## 14\. Counter Cross-Checks")) { throw "summary.md missing Section 14" }
        $csvHeader = (Get-Content -LiteralPath $res.results_csv -TotalCount 1)
        if ($csvHeader -match "Unaccounted") { throw "results.csv must not contain Unaccounted column" }
        Write-Host ("  Verified {0} synthetic runs, slope={1} MiB/hr, candidate_best=PASS, GPU mismatch flag=PASS, 14 sections=PASS" -f $res.all_runs.Count, $s6Found[0].slope_priv_mib_hr)
        Write-Host "SelfTest PASS"
        exit 0
    } finally {
        Remove-Item -LiteralPath $tmpRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}

if ([string]::IsNullOrWhiteSpace($EvidenceDir)) {
    throw "Pass -EvidenceDir <path> or -SelfTest."
}
$outRes = Invoke-BundleAnalysis $EvidenceDir $OutDir $WarmupSec $FpsGate
Write-Host ("Analysis complete: {0} ({1} valid / {2} excluded)" -f $outRes.summary_md, $outRes.valid_runs.Count, $outRes.invalid_runs.Count)
