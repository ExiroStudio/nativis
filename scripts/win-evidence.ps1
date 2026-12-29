<#
.SYNOPSIS
    Collects repeatable Windows runtime, memory, D3D11VA, and GPU counter evidence for Nativis.
.DESCRIPTION
    Windows PowerShell 5.1 compatible (no PS7 syntax, pure ASCII).
    Runs a shuffled/interleaved matrix of NATIVIS_* modes using NATIVIS_FRAME_TRACE,
    samples process + PDH English GPU counters externally, snapshots VirtualQueryEx regions,
    collects WER/TDR events, redacts host/user identifiers by default, and packages a ZIP + SHA256SUMS.
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\win-evidence.ps1 -SelfTest
    powershell -ExecutionPolicy Bypass -File scripts\win-evidence.ps1 -DryRun -Clips C:\clips\4k.mp4
#>
[CmdletBinding()]
param(
    [string]$NativisExe = "",
    [string[]]$Clips = @(),
    [string]$ConfigPath = "",
    [string[]]$DownscaleModes = @("off", "cpu", "gpu", "auto"),
    [string[]]$ZeroCopyModes = @("0", "1"),
    [string[]]$GpuPreferences = @("minimum_power", "high_performance", "auto"),
    [int]$Repeats = 3,
    [int]$WarmupSec = 10,
    [int]$DurationSec = 60,
    [int]$CooldownSec = 15,
    [int]$SampleIntervalMs = 250,
    [int]$OsSampleInterval = 1,
    [int]$MaxSilenceSec = 15,
    [string]$OutDir = "",
    [int]$Seed = 0,
    [switch]$DryRun,
    [switch]$SelfTest,
    [switch]$NoRedact,
    [switch]$Etl
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# --- Optional .psd1 / .json config override ---
if (-not [string]::IsNullOrWhiteSpace($ConfigPath)) {
    if (-not (Test-Path -LiteralPath $ConfigPath)) {
        throw "ConfigPath not found: $ConfigPath"
    }
    $ext = [System.IO.Path]::GetExtension($ConfigPath).ToLowerInvariant()
    $cfg = $null
    if ($ext -eq ".psd1") {
        $cfg = Import-PowerShellDataFile -Path $ConfigPath
    } elseif ($ext -eq ".json") {
        $cfg = Get-Content -LiteralPath $ConfigPath -Raw | ConvertFrom-Json
    } else {
        throw "Unsupported config extension '$ext' (expected .psd1 or .json)"
    }
    if ($null -ne $cfg) {
        if ($cfg -is [hashtable]) {
            if ($cfg.ContainsKey("NativisExe") -and [string]::IsNullOrWhiteSpace($NativisExe)) { $NativisExe = [string]$cfg["NativisExe"] }
            if ($cfg.ContainsKey("Clips") -and $Clips.Count -eq 0) { $Clips = @($cfg["Clips"]) }
            if ($cfg.ContainsKey("DownscaleModes")) { $DownscaleModes = @($cfg["DownscaleModes"]) }
            if ($cfg.ContainsKey("ZeroCopyModes")) { $ZeroCopyModes = @($cfg["ZeroCopyModes"]) }
            if ($cfg.ContainsKey("GpuPreferences")) { $GpuPreferences = @($cfg["GpuPreferences"]) }
            if ($cfg.ContainsKey("Repeats")) { $Repeats = [int]$cfg["Repeats"] }
            if ($cfg.ContainsKey("WarmupSec")) { $WarmupSec = [int]$cfg["WarmupSec"] }
            if ($cfg.ContainsKey("DurationSec")) { $DurationSec = [int]$cfg["DurationSec"] }
            if ($cfg.ContainsKey("CooldownSec")) { $CooldownSec = [int]$cfg["CooldownSec"] }
            if ($cfg.ContainsKey("SampleIntervalMs")) { $SampleIntervalMs = [int]$cfg["SampleIntervalMs"] }
            if ($cfg.ContainsKey("OsSampleInterval")) { $OsSampleInterval = [int]$cfg["OsSampleInterval"] }
            if ($cfg.ContainsKey("MaxSilenceSec")) { $MaxSilenceSec = [int]$cfg["MaxSilenceSec"] }
        } else {
            if ($null -ne $cfg.PSObject.Properties["NativisExe"] -and [string]::IsNullOrWhiteSpace($NativisExe)) { $NativisExe = [string]$cfg.NativisExe }
            if ($null -ne $cfg.PSObject.Properties["Clips"] -and $Clips.Count -eq 0) { $Clips = @($cfg.Clips) }
            if ($null -ne $cfg.PSObject.Properties["DownscaleModes"]) { $DownscaleModes = @($cfg.DownscaleModes) }
            if ($null -ne $cfg.PSObject.Properties["ZeroCopyModes"]) { $ZeroCopyModes = @($cfg.ZeroCopyModes) }
            if ($null -ne $cfg.PSObject.Properties["GpuPreferences"]) { $GpuPreferences = @($cfg.GpuPreferences) }
            if ($null -ne $cfg.PSObject.Properties["Repeats"]) { $Repeats = [int]$cfg.Repeats }
            if ($null -ne $cfg.PSObject.Properties["WarmupSec"]) { $WarmupSec = [int]$cfg.WarmupSec }
            if ($null -ne $cfg.PSObject.Properties["DurationSec"]) { $DurationSec = [int]$cfg.DurationSec }
            if ($null -ne $cfg.PSObject.Properties["CooldownSec"]) { $CooldownSec = [int]$cfg.CooldownSec }
            if ($null -ne $cfg.PSObject.Properties["SampleIntervalMs"]) { $SampleIntervalMs = [int]$cfg.SampleIntervalMs }
            if ($null -ne $cfg.PSObject.Properties["OsSampleInterval"]) { $OsSampleInterval = [int]$cfg.OsSampleInterval }
            if ($null -ne $cfg.PSObject.Properties["MaxSilenceSec"]) { $MaxSilenceSec = [int]$cfg.MaxSilenceSec }
        }
    }
}

# --- Privacy redaction helpers ---
function Get-ShortHash([string]$Text) {
    if ([string]::IsNullOrEmpty($Text)) { return "empty" }
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $bytes = [System.Text.Encoding]::UTF8.GetBytes($Text)
        $hash = $sha.ComputeHash($bytes)
        $sb = New-Object System.Text.StringBuilder
        for ($i = 0; $i -lt 4; $i++) {
            [void]$sb.Append($hash[$i].ToString("x2"))
        }
        return $sb.ToString()
    } finally {
        $sha.Dispose()
    }
}

$RedactActive = (-not $NoRedact.IsPresent)
$HostToken = if ($RedactActive) { "HOST-" + (Get-ShortHash $env:COMPUTERNAME) } else { $env:COMPUTERNAME }
$UserToken = if ($RedactActive) { "USER-" + (Get-ShortHash $env:USERNAME) } else { $env:USERNAME }

function Protect-Text([string]$Value) {
    if (-not $RedactActive -or [string]::IsNullOrEmpty($Value)) {
        return $Value
    }
    $out = $Value
    if (-not [string]::IsNullOrEmpty($env:USERPROFILE)) {
        $out = $out.Replace($env:USERPROFILE, "<USERPROFILE>")
    }
    if (-not [string]::IsNullOrEmpty($env:COMPUTERNAME)) {
        $out = $out.Replace($env:COMPUTERNAME, $HostToken)
    }
    if (-not [string]::IsNullOrEmpty($env:USERNAME)) {
        $out = $out.Replace($env:USERNAME, $UserToken)
    }
    return $out
}

function Get-UtcMsNow {
    return [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
}

function Get-FileSha256([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return "" }
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

# --- Native P/Invoke helper (Memory counters, PDH English counters, VirtualQueryEx) ---
$NativeCode = @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class NativisWinProbe {
    [StructLayout(LayoutKind.Sequential)]
    public struct PROCESS_MEMORY_COUNTERS_EX {
        public uint cb;
        public uint PageFaultCount;
        public UIntPtr PeakWorkingSetSize;
        public UIntPtr WorkingSetSize;
        public UIntPtr QuotaPeakPagedPoolUsage;
        public UIntPtr QuotaPagedPoolUsage;
        public UIntPtr QuotaPeakNonPagedPoolUsage;
        public UIntPtr QuotaNonPagedPoolUsage;
        public UIntPtr PagefileUsage;
        public UIntPtr PeakPagefileUsage;
        public UIntPtr PrivateUsage;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct PROCESS_MEMORY_COUNTERS_EX2 {
        public uint cb;
        public uint PageFaultCount;
        public UIntPtr PeakWorkingSetSize;
        public UIntPtr WorkingSetSize;
        public UIntPtr QuotaPeakPagedPoolUsage;
        public UIntPtr QuotaPagedPoolUsage;
        public UIntPtr QuotaPeakNonPagedPoolUsage;
        public UIntPtr QuotaNonPagedPoolUsage;
        public UIntPtr PagefileUsage;
        public UIntPtr PeakPagefileUsage;
        public UIntPtr PrivateUsage;
        public UIntPtr PrivateWorkingSetSize;
        public ulong SharedCommitUsage;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct MEMORY_BASIC_INFORMATION {
        public IntPtr BaseAddress;
        public IntPtr AllocationBase;
        public uint AllocationProtect;
        public UIntPtr RegionSize;
        public uint State;
        public uint Protect;
        public uint Type;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct PDH_FMT_COUNTERVALUE_DOUBLE {
        public uint CStatus;
        public double doubleValue;
    }

    public const uint PROCESS_QUERY_INFORMATION = 0x0400;
    public const uint PROCESS_VM_READ = 0x0010;
    public const uint PDH_FMT_DOUBLE = 0x00000200;

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern IntPtr OpenProcess(uint dwDesiredAccess, bool bInheritHandle, int dwProcessId);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool CloseHandle(IntPtr hObject);

    [DllImport("psapi.dll", SetLastError = true)]
    public static extern bool GetProcessMemoryInfo(IntPtr Process, out PROCESS_MEMORY_COUNTERS_EX2 ppsmemCounters, uint cb);

    [DllImport("psapi.dll", SetLastError = true)]
    public static extern bool GetProcessMemoryInfo(IntPtr Process, out PROCESS_MEMORY_COUNTERS_EX ppsmemCounters, uint cb);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern UIntPtr VirtualQueryEx(IntPtr hProcess, IntPtr lpAddress, out MEMORY_BASIC_INFORMATION lpBuffer, UIntPtr dwLength);

    [DllImport("pdh.dll", CharSet = CharSet.Unicode)]
    public static extern int PdhOpenQueryW(string szDataSource, IntPtr dwUserData, out IntPtr phQuery);

    [DllImport("pdh.dll", CharSet = CharSet.Unicode)]
    public static extern int PdhAddEnglishCounterW(IntPtr hQuery, string szFullCounterPath, IntPtr dwUserData, out IntPtr phCounter);

    [DllImport("pdh.dll")]
    public static extern int PdhCollectQueryData(IntPtr hQuery);

    [DllImport("pdh.dll")]
    public static extern int PdhGetFormattedCounterValue(IntPtr hCounter, uint dwFormat, IntPtr lpdwType, out PDH_FMT_COUNTERVALUE_DOUBLE pValue);

    [DllImport("pdh.dll")]
    public static extern int PdhCloseQuery(IntPtr hQuery);

    public sealed class ProcessMemSnapshot {
        public bool Ok;
        public bool UsedEx2;
        public ulong WorkingSet;
        public ulong PrivateBytes;
        public ulong PrivateWorkingSet;
        public ulong PeakWorkingSet;
    }

    public static ProcessMemSnapshot ReadProcessMemory(int pid) {
        var res = new ProcessMemSnapshot();
        IntPtr h = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid);
        if (h == IntPtr.Zero) return res;
        try {
            PROCESS_MEMORY_COUNTERS_EX2 ex2;
            uint cb2 = (uint)Marshal.SizeOf(typeof(PROCESS_MEMORY_COUNTERS_EX2));
            if (GetProcessMemoryInfo(h, out ex2, cb2)) {
                res.Ok = true;
                res.UsedEx2 = true;
                res.WorkingSet = ex2.WorkingSetSize.ToUInt64();
                res.PrivateBytes = ex2.PrivateUsage.ToUInt64();
                res.PrivateWorkingSet = ex2.PrivateWorkingSetSize.ToUInt64();
                res.PeakWorkingSet = ex2.PeakWorkingSetSize.ToUInt64();
                return res;
            }
            PROCESS_MEMORY_COUNTERS_EX ex;
            uint cb1 = (uint)Marshal.SizeOf(typeof(PROCESS_MEMORY_COUNTERS_EX));
            if (GetProcessMemoryInfo(h, out ex, cb1)) {
                res.Ok = true;
                res.UsedEx2 = false;
                res.WorkingSet = ex.WorkingSetSize.ToUInt64();
                res.PrivateBytes = ex.PrivateUsage.ToUInt64();
                res.PrivateWorkingSet = 0;
                res.PeakWorkingSet = ex.PeakWorkingSetSize.ToUInt64();
            }
            return res;
        } finally {
            CloseHandle(h);
        }
    }

    public sealed class RegionSummaryRow {
        public string Kind;
        public ulong BaseAddr;
        public ulong SizeBytes;
        public uint State;
        public uint Type;
        public uint Protect;
    }

    public static List<RegionSummaryRow> DumpTopRegions(int pid, int topN, out string error) {
        error = "";
        var committed = new List<RegionSummaryRow>();
        var totals = new Dictionary<string, ulong>();
        IntPtr h = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid);
        if (h == IntPtr.Zero) {
            error = "OpenProcess failed: " + Marshal.GetLastWin32Error();
            return committed;
        }
        try {
            long addr = 0;
            long maxAddr = IntPtr.Size == 8 ? 0x7FFFFFFFFFFFL : 0x7FFFFFFFL;
            UIntPtr mbiSize = (UIntPtr)Marshal.SizeOf(typeof(MEMORY_BASIC_INFORMATION));
            int iter = 0;
            while (addr < maxAddr && iter < 200000) {
                iter++;
                MEMORY_BASIC_INFORMATION mbi;
                UIntPtr ret = VirtualQueryEx(h, (IntPtr)addr, out mbi, mbiSize);
                if (ret == UIntPtr.Zero) break;
                ulong sz = mbi.RegionSize.ToUInt64();
                if (sz == 0) break;
                if (mbi.State == 0x1000) { // MEM_COMMIT
                    string key = string.Format("TYPE_{0:X}_PROT_{1:X}", mbi.Type, mbi.Protect);
                    ulong prev = 0;
                    totals.TryGetValue(key, out prev);
                    totals[key] = prev + sz;
                    committed.Add(new RegionSummaryRow {
                        Kind = "TOP_REGION",
                        BaseAddr = (ulong)mbi.BaseAddress.ToInt64(),
                        SizeBytes = sz,
                        State = mbi.State,
                        Type = mbi.Type,
                        Protect = mbi.Protect
                    });
                }
                long next = (long)mbi.BaseAddress.ToInt64() + (long)sz;
                if (next <= addr) break;
                addr = next;
            }
        } finally {
            CloseHandle(h);
        }
        committed.Sort((a, b) => b.SizeBytes.CompareTo(a.SizeBytes));
        var output = new List<RegionSummaryRow>();
        foreach (var kv in totals) {
            output.Add(new RegionSummaryRow {
                Kind = "SUMMARY_" + kv.Key,
                BaseAddr = 0,
                SizeBytes = kv.Value,
                State = 0x1000,
                Type = 0,
                Protect = 0
            });
        }
        int limit = Math.Min(topN, committed.Count);
        for (int i = 0; i < limit; i++) {
            output.Add(committed[i]);
        }
        return output;
    }

    public sealed class PdhSampler : IDisposable {
        private IntPtr _query = IntPtr.Zero;
        private readonly Dictionary<string, IntPtr> _counters = new Dictionary<string, IntPtr>();
        public readonly List<string> Warnings = new List<string>();

        public PdhSampler() {
            int rc = PdhOpenQueryW(null, IntPtr.Zero, out _query);
            if (rc != 0) {
                Warnings.Add("PdhOpenQueryW failed: 0x" + rc.ToString("X8"));
                _query = IntPtr.Zero;
            }
        }

        public bool AddEnglish(string key, string path) {
            if (_query == IntPtr.Zero) return false;
            IntPtr h;
            int rc = PdhAddEnglishCounterW(_query, path, IntPtr.Zero, out h);
            if (rc == 0) {
                _counters[key] = h;
                return true;
            }
            Warnings.Add(key + " unavailable (" + path + "): 0x" + rc.ToString("X8"));
            return false;
        }

        public void WarmupCollect() {
            if (_query != IntPtr.Zero && _counters.Count > 0) {
                PdhCollectQueryData(_query);
            }
        }

        public Dictionary<string, double> Collect() {
            var map = new Dictionary<string, double>();
            if (_query == IntPtr.Zero || _counters.Count == 0) return map;
            int rc = PdhCollectQueryData(_query);
            if (rc != 0) return map;
            foreach (var kv in _counters) {
                PDH_FMT_COUNTERVALUE_DOUBLE val;
                int f = PdhGetFormattedCounterValue(kv.Value, PDH_FMT_DOUBLE, IntPtr.Zero, out val);
                if (f == 0 && val.CStatus <= 1) {
                    map[kv.Key] = val.doubleValue;
                }
            }
            return map;
        }

        public void Dispose() {
            if (_query != IntPtr.Zero) {
                PdhCloseQuery(_query);
                _query = IntPtr.Zero;
            }
        }
    }
}
'@

$ProbeLoaded = $false
$ProbeLoadError = ""
try {
    Add-Type -TypeDefinition $NativeCode -Language CSharp
    $ProbeLoaded = $true
} catch {
    $ProbeLoadError = $_.Exception.Message
}

function Test-CounterSetExists([string]$SetName) {
    try {
        $sets = Get-Counter -ListSet $SetName -ErrorAction Stop
        return ($null -ne $sets)
    } catch {
        return $false
    }
}

function Test-IsAdmin {
    try {
        $id = [Security.Principal.WindowsIdentity]::GetCurrent()
        $p = New-Object Security.Principal.WindowsPrincipal($id)
        return $p.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    } catch {
        return $false
    }
}

# --- Environment fingerprint ---
function Collect-EnvFingerprint([string]$OutJsonPath, [string]$DxDiagPath) {
    $os = Get-CimInstance Win32_OperatingSystem -ErrorAction SilentlyContinue
    $cs = Get-CimInstance Win32_ComputerSystem -ErrorAction SilentlyContinue
    $cpus = @(Get-CimInstance Win32_Processor -ErrorAction SilentlyContinue)
    $gpus = @(Get-CimInstance Win32_VideoController -ErrorAction SilentlyContinue)
    $bat = @(Get-CimInstance Win32_Battery -ErrorAction SilentlyContinue)

    $powerScheme = ""
    try {
        $powerScheme = (& powercfg /getactivescheme 2>$null | Out-String).Trim()
    } catch {}

    $dxdiagInfo = @{
        Ran = $false
        FeatureLevels = ""
        DriverModel = ""
        DedicatedMemory = ""
        SharedMemory = ""
        RawPath = ""
    }
    if (-not [string]::IsNullOrWhiteSpace($DxDiagPath)) {
        try {
            $p = Start-Process -FilePath "dxdiag.exe" -ArgumentList @("/t", $DxDiagPath) -Wait -PassThru -WindowStyle Hidden
            if ($p.ExitCode -eq 0 -and (Test-Path -LiteralPath $DxDiagPath)) {
                $dxdiagInfo.Ran = $true
                $dxdiagInfo.RawPath = [System.IO.Path]::GetFileName($DxDiagPath)
                $dxText = Get-Content -LiteralPath $DxDiagPath -ErrorAction SilentlyContinue
                $fl = ($dxText | Select-String -Pattern "Feature Levels:" | Select-Object -First 1)
                $dm = ($dxText | Select-String -Pattern "Driver Model:" | Select-Object -First 1)
                $ded = ($dxText | Select-String -Pattern "Dedicated Memory:" | Select-Object -First 1)
                $shr = ($dxText | Select-String -Pattern "Shared Memory:" | Select-Object -First 1)
                if ($null -ne $fl) { $dxdiagInfo.FeatureLevels = $fl.Line.Trim() }
                if ($null -ne $dm) { $dxdiagInfo.DriverModel = $dm.Line.Trim() }
                if ($null -ne $ded) { $dxdiagInfo.DedicatedMemory = $ded.Line.Trim() }
                if ($null -ne $shr) { $dxdiagInfo.SharedMemory = $shr.Line.Trim() }
                if ($RedactActive) {
                    $raw = Get-Content -LiteralPath $DxDiagPath -Raw
                    Set-Content -LiteralPath $DxDiagPath -Value (Protect-Text $raw) -Encoding ASCII
                }
            }
        } catch {}
    }

    $gpuList = @()
    $virtualAdapter = $false
    foreach ($g in $gpus) {
        $gName = [string]$g.Name
        if ($gName -match "Hyper-V|Basic Display|VMware|VirtualBox|QXL|Red Hat|VirtIO|Remote Display|MIRAGE") {
            $virtualAdapter = $true
        }
        $gpuList += @{
            Name = $gName
            DriverVersion = [string]$g.DriverVersion
            AdapterRAM = [string]$g.AdapterRAM
            PNPDeviceID = [string]$g.PNPDeviceID
            VideoProcessor = [string]$g.VideoProcessor
        }
    }

    $hypervisor = $false
    if ($null -ne $cs -and $null -ne $cs.HypervisorPresent) {
        $hypervisor = [bool]$cs.HypervisorPresent
    }
    $csModel = if ($null -ne $cs) { [string]$cs.Model } else { "" }
    $csMfg = if ($null -ne $cs) { [string]$cs.Manufacturer } else { "" }
    $isVm = $virtualAdapter -or ($csModel -match "Virtual|VMware|QEMU|KVM|Bochs|HVM") -or ($csMfg -match "Xen|QEMU|VMware|innotek|Parallels")

    $gpuProcCounter = Test-CounterSetExists "GPU Process Memory"
    $gpuAdapterCounter = Test-CounterSetExists "GPU Adapter Memory"
    $hasEx2 = $false
    if ($ProbeLoaded) {
        $selfSnap = [NativisWinProbe]::ReadProcessMemory($PID)
        $hasEx2 = $selfSnap.UsedEx2
    }

    $d3d11HwLikely = (-not $virtualAdapter) -and ($gpuList.Count -gt 0)
    $verdict = @{
        d3d11va_hardware_available_likely = $d3d11HwLikely
        virtual_adapter_detected = $virtualAdapter
        vm_detected = $isVm
        gpu_process_memory_counter_available = $gpuProcCounter
        gpu_adapter_memory_counter_available = $gpuAdapterCounter
        process_memory_counters_ex2_supported = $hasEx2
        notes = if ($virtualAdapter) {
            "Virtual display adapter detected; results are NOT valid for hardware D3D11VA/UMA VRAM attribution."
        } elseif (-not $gpuProcCounter) {
            "GPU Process Memory counters unavailable (pre-Win10 1709 or disabled); external GPU attribution limited."
        } else {
            "Physical display adapter and WDDM GPU counters detected (runtime log still verifies active d3d11va decode)."
        }
    }

    $envObj = @{
        schema = 1
        collected_utc = [DateTimeOffset]::UtcNow.ToString("o")
        redacted = $RedactActive
        host = $HostToken
        user = $UserToken
        os = @{
            caption = if ($null -ne $os) { [string]$os.Caption } else { "" }
            version = if ($null -ne $os) { [string]$os.Version } else { "" }
            build_number = if ($null -ne $os) { [string]$os.BuildNumber } else { "" }
            mui_languages = if ($null -ne $os -and $null -ne $os.MUILanguages) { @($os.MUILanguages) } else { @() }
        }
        system = @{
            manufacturer = $csMfg
            model = $csModel
            total_physical_memory_bytes = if ($null -ne $cs) { [uint64]$cs.TotalPhysicalMemory } else { 0 }
            hypervisor_present = $hypervisor
            power_scheme = $powerScheme
            on_battery = ($bat.Count -gt 0 -and $bat[0].BatteryStatus -eq 1)
        }
        cpus = @($cpus | ForEach-Object {
            @{
                name = [string]$_.Name
                cores = $_.NumberOfCores
                logical_processors = $_.NumberOfLogicalProcessors
            }
        })
        adapters = $gpuList
        dxdiag = $dxdiagInfo
        probe = @{
            pinvoke_loaded = $ProbeLoaded
            pinvoke_error = $ProbeLoadError
            is_admin = (Test-IsAdmin)
        }
        verdict = $verdict
    }

    if (-not [string]::IsNullOrWhiteSpace($OutJsonPath)) {
        $json = $envObj | ConvertTo-Json -Depth 6
        Set-Content -LiteralPath $OutJsonPath -Value $json -Encoding ASCII
    }
    return $envObj
}

# --- Resolve binary ---
if ([string]::IsNullOrWhiteSpace($NativisExe)) {
    $candidates = @(
        ".\target\release\nativis.exe",
        ".\nativis.exe",
        ".\target\debug\nativis.exe"
    )
    foreach ($c in $candidates) {
        if (Test-Path -LiteralPath $c) {
            $NativisExe = (Resolve-Path -LiteralPath $c).Path
            break
        }
    }
}

# --- SelfTest mode ---
if ($SelfTest.IsPresent) {
    Write-Host "=== Nativis win-evidence.ps1 SelfTest ==="
    Write-Host ("PSVersion: " + $PSVersionTable.PSVersion.ToString())
    Write-Host ("P/Invoke loaded: " + $ProbeLoaded + $(if (-not $ProbeLoaded) { " ($ProbeLoadError)" } else { "" }))
    if ($ProbeLoaded) {
        $snap = [NativisWinProbe]::ReadProcessMemory($PID)
        Write-Host ("GetProcessMemoryInfo OK=" + $snap.Ok + " UsedEx2=" + $snap.UsedEx2 + " WS=" + $snap.WorkingSet + " PrivWS=" + $snap.PrivateWorkingSet)
        $pdh = New-Object NativisWinProbe+PdhSampler
        $okCpu = $pdh.AddEnglish("sys_cpu", "\Processor(_Total)\% Processor Time")
        $okGpu = $pdh.AddEnglish("gpu_proc_ded", "\GPU Process Memory(*)\Dedicated Usage")
        $okGpuShr = $pdh.AddEnglish("gpu_proc_shr", "\GPU Process Memory(*)\Shared Usage")
        $okGpuAdp = $pdh.AddEnglish("gpu_adp_ded", "\GPU Adapter Memory(*)\Dedicated Usage")
        $pdh.Dispose()
        Write-Host ("PDH English sys_cpu=$okCpu gpu_proc_ded=$okGpu gpu_proc_shr=$okGpuShr gpu_adapter_ded=$okGpuAdp")
        $regErr = ""
        $regs = [NativisWinProbe]::DumpTopRegions($PID, 3, [ref]$regErr)
        Write-Host ("VirtualQueryEx count=" + $regs.Count + $(if ($regErr) { " err=$regErr" } else { "" }))
    }
    $envSummary = Collect-EnvFingerprint "" ""
    Write-Host ("Adapters: " + (($envSummary.adapters | ForEach-Object { $_.Name }) -join "; "))
    Write-Host ("Verdict: d3d11va_hw_likely=" + $envSummary.verdict.d3d11va_hardware_available_likely + " virtual_adapter=" + $envSummary.verdict.virtual_adapter_detected + " gpu_counters=" + $envSummary.verdict.gpu_process_memory_counter_available)
    if ($Etl.IsPresent -and (-not (Test-IsAdmin))) {
        Write-Warning "-Etl requested, but current shell is NOT Administrator; wpr.exe requires elevation."
    }
    if (-not [string]::IsNullOrWhiteSpace($NativisExe)) {
        Write-Host ("NativisExe: " + (Protect-Text $NativisExe) + " (exists=" + (Test-Path -LiteralPath $NativisExe) + ")")
    } else {
        Write-Warning "NativisExe not found in default paths; pass -NativisExe <path>."
    }
    exit 0
}

# --- Build randomized run matrix ---
if ($Clips.Count -eq 0) {
    throw "No -Clips specified. Pass -Clips @('path1.mp4', ...) or use -ConfigPath, or run -SelfTest."
}

$matrix = New-Object System.Collections.Generic.List[hashtable]
for ($r = 1; $r -le $Repeats; $r++) {
    foreach ($clip in $Clips) {
        foreach ($ds in $DownscaleModes) {
            foreach ($zc in $ZeroCopyModes) {
                foreach ($gp in $GpuPreferences) {
                    $matrix.Add(@{
                        round = $r
                        clip = $clip
                        downscale = $ds
                        zero_copy = $zc
                        gpu_pref = $gp
                    })
                }
            }
        }
    }
}

$arr = $matrix.ToArray()
if ($Seed -ne 0) {
    $rng = New-Object System.Random($Seed)
} else {
    $rng = New-Object System.Random
}
for ($i = $arr.Length - 1; $i -gt 0; $i--) {
    $j = $rng.Next(0, $i + 1)
    $tmp = $arr[$i]
    $arr[$i] = $arr[$j]
    $arr[$j] = $tmp
}

$totalPerRunSec = $WarmupSec + $DurationSec + $CooldownSec
$estTotalSec = $arr.Length * $totalPerRunSec

if ($DryRun.IsPresent) {
    Write-Host "=== DryRun: Shuffled Matrix Plan ==="
    Write-Host ("NativisExe: " + $(if ($NativisExe) { Protect-Text $NativisExe } else { "<unset>" }))
    Write-Host ("Runs: " + $arr.Length + " (" + $Clips.Count + " clips x " + $DownscaleModes.Count + " downscale x " + $ZeroCopyModes.Count + " zero_copy x " + $GpuPreferences.Count + " gpu_pref x " + $Repeats + " repeats)")
    Write-Host ("Per run: warmup=" + $WarmupSec + "s duration=" + $DurationSec + "s cooldown=" + $CooldownSec + "s | Estimated total: " + [Math]::Round($estTotalSec / 60.0, 1) + " min")
    $idx = 0
    foreach ($item in $arr) {
        $idx++
        Write-Host ("  [{0:D3}] r{1} clip={2} ds={3} zc={4} gp={5}" -f $idx, $item.round, [System.IO.Path]::GetFileName($item.clip), $item.downscale, $item.zero_copy, $item.gpu_pref)
    }
    exit 0
}

if ([string]::IsNullOrWhiteSpace($NativisExe) -or (-not (Test-Path -LiteralPath $NativisExe))) {
    throw "NativisExe not found: '$NativisExe'. Pass -NativisExe <path>."
}
$NativisExe = (Resolve-Path -LiteralPath $NativisExe).Path

if ($Etl.IsPresent) {
    if (-not (Test-IsAdmin)) {
        throw "-Etl requires Administrator privileges for wpr.exe."
    }
    Write-Warning "-Etl enabled: ETL traces can grow to hundreds of MB / GB per run and require Windows Performance Analyzer (WPA)."
}

# --- Prepare output directory ---
$stamp = (Get-Date).ToUniversalTime().ToString("yyyyMMdd-HHmmssZ")
if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path (Get-Location).Path ("evidence-" + $stamp)
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$OutDir = (Resolve-Path -LiteralPath $OutDir).Path

Write-Host "Collecting environment fingerprint..."
$envJsonPath = Join-Path $OutDir "env.json"
$dxDiagPath = Join-Path $OutDir "dxdiag.txt"
$envData = Collect-EnvFingerprint $envJsonPath $dxDiagPath

# --- Binary + DLL + Clip Manifest ---
$exeDir = [System.IO.Path]::GetDirectoryName($NativisExe)
$dllList = @()
foreach ($dll in (Get-ChildItem -LiteralPath $exeDir -Filter "*.dll" -ErrorAction SilentlyContinue)) {
    $dllList += @{
        name = $dll.Name
        size_bytes = $dll.Length
        sha256 = (Get-FileSha256 $dll.FullName)
    }
}

# Do NOT execute nativis here: it has no --version flag, so `nativis --version` is treated as a
# wallpaper path (starts/blocks as a daemon that falls back to nativis-sample.png, or sends SetWallpaper
# "--version" to a running daemon, and overwrites active_wallpaper in config.json).
$exeVer = ""
try { $exeVer = [string](Get-Item -LiteralPath $NativisExe).VersionInfo.FileVersion } catch {}

$ffprobeCmd = Get-Command "ffprobe.exe" -ErrorAction SilentlyContinue
$vmmapCmd = Get-Command "vmmap.exe" -ErrorAction SilentlyContinue

$clipManifest = @()
foreach ($c in $Clips) {
    $resolved = (Resolve-Path -LiteralPath $c).Path
    $fi = Get-Item -LiteralPath $resolved
    $probeJson = $null
    if ($null -ne $ffprobeCmd) {
        try {
            $rawProbe = (& $ffprobeCmd.Source -v quiet -print_format json -show_format -show_streams $resolved 2>$null | Out-String)
            if (-not [string]::IsNullOrWhiteSpace($rawProbe)) {
                $probeJson = ($rawProbe | ConvertFrom-Json)
            }
        } catch {}
    }
    $clipManifest += @{
        name = $fi.Name
        path = (Protect-Text $resolved)
        size_bytes = $fi.Length
        sha256 = (Get-FileSha256 $resolved)
        ffprobe = $probeJson
    }
}

# --- Execute runs ---
function Stop-NativisDaemon {
    # nativis <clip> hands off to an already-running daemon over IPC and exits, so a leftover
    # daemon silently invalidates a run. Stop it gracefully, then force-kill any remaining
    # process with the same image name. Returns the number of processes still alive.
    param([string]$Exe)
    $name = [System.IO.Path]::GetFileNameWithoutExtension($Exe)
    try { [void](& $Exe stop 2>&1 | Out-String) } catch {}
    Start-Sleep -Milliseconds 700
    foreach ($p in @(Get-Process -Name $name -ErrorAction SilentlyContinue)) {
        try { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } catch {}
    }
    Start-Sleep -Milliseconds 700
    return @(Get-Process -Name $name -ErrorAction SilentlyContinue).Count
}

$leftover = Stop-NativisDaemon -Exe $NativisExe
if ($leftover -gt 0) {
    throw "Could not stop existing nativis process(es) ($leftover left). Stop them manually and re-run."
}

$runRecords = @()
$runIndex = 0
$targetActiveSeconds = $WarmupSec + $DurationSec

foreach ($item in $arr) {
    $runIndex++
    $clipResolved = (Resolve-Path -LiteralPath $item.clip).Path
    $clipBase = [System.IO.Path]::GetFileNameWithoutExtension($clipResolved)
    $tag = "r{0:D3}_rnd{1}_{2}_ds-{3}_zc-{4}_gp-{5}" -f $runIndex, $item.round, $clipBase, $item.downscale, $item.zero_copy, $item.gpu_pref
    $runDir = Join-Path $OutDir ("run-" + $tag)
    New-Item -ItemType Directory -Force -Path $runDir | Out-Null

    $tracePath = Join-Path $runDir "trace-frames.csv"
    $stdoutPath = Join-Path $runDir "app-stdout.log"
    $stderrPath = Join-Path $runDir "app-stderr.log"
    $samplerPath = Join-Path $runDir "sampler.csv"
    $eventsPath = Join-Path $runDir "events.json"
    $metaPath = Join-Path $runDir "run-meta.json"

    Write-Host ("[{0}/{1}] Running {2} ..." -f $runIndex, $arr.Length, $tag)

    $leftover = Stop-NativisDaemon -Exe $NativisExe
    if ($leftover -gt 0) {
        throw "A nativis process is still alive before run $runIndex; refusing to measure the wrong process."
    }

    # Save & set child env vars cleanly (Process scope only; restore in finally)
    $envKeys = @("NATIVIS_VIDEO_DOWNSCALE", "NATIVIS_D3D11_ZERO_COPY", "NATIVIS_D3D11_GPU_PREFERENCE", "NATIVIS_FRAME_TRACE", "NATIVIS_FRAME_TRACE_OS_INTERVAL", "NATIVIS_LOG", "RUST_LOG")
    $savedEnv = @{}
    foreach ($k in $envKeys) {
        $savedEnv[$k] = [System.Environment]::GetEnvironmentVariable($k, "Process")
    }

    $etlActive = $false
    $proc = $null
    $startUtcMs = Get-UtcMsNow
    $endUtcMs = $startUtcMs
    $hangDetected = $false
    $baselineAfterOpen = $null
    $openRegDumped = $false
    $steadyRegDumped = $false
    $closeRegDumped = $false
    $exitCode = $null

    try {
        [System.Environment]::SetEnvironmentVariable("NATIVIS_VIDEO_DOWNSCALE", [string]$item.downscale, "Process")
        [System.Environment]::SetEnvironmentVariable("NATIVIS_D3D11_ZERO_COPY", [string]$item.zero_copy, "Process")
        [System.Environment]::SetEnvironmentVariable("NATIVIS_D3D11_GPU_PREFERENCE", [string]$item.gpu_pref, "Process")
        [System.Environment]::SetEnvironmentVariable("NATIVIS_FRAME_TRACE", $tracePath, "Process")
        [System.Environment]::SetEnvironmentVariable("NATIVIS_FRAME_TRACE_OS_INTERVAL", [string]$OsSampleInterval, "Process")
        if ([string]::IsNullOrWhiteSpace($savedEnv["RUST_LOG"])) {
            [System.Environment]::SetEnvironmentVariable("RUST_LOG", "info", "Process")
        }

        if ($Etl.IsPresent) {
            try {
                & wpr -start GeneralProfile -start GPU | Out-Null
                $etlActive = $true
            } catch {
                Write-Warning "Failed to start WPR ETL: $($_.Exception.Message)"
            }
        }

        $proc = Start-Process -FilePath $NativisExe -ArgumentList @($clipResolved) -RedirectStandardOutput $stdoutPath -RedirectStandardError $stderrPath -PassThru

        # Setup PDH sampler scoped to PID
        $pdh = $null
        $logicalCpus = [Environment]::ProcessorCount
        $lastProcCpu = $null
        $lastCpuSampleMs = $startUtcMs
        if ($ProbeLoaded) {
            $pdh = New-Object NativisWinProbe+PdhSampler
            [void]$pdh.AddEnglish("sys_cpu", "\Processor(_Total)\% Processor Time")
            $pidPrefix = "pid_" + $proc.Id + "_*"
            [void]$pdh.AddEnglish("gpu_ded", "\GPU Process Memory(" + $pidPrefix + ")\Dedicated Usage")
            [void]$pdh.AddEnglish("gpu_shr", "\GPU Process Memory(" + $pidPrefix + ")\Shared Usage")
            [void]$pdh.AddEnglish("gpu_tot", "\GPU Process Memory(" + $pidPrefix + ")\Total Committed")
            [void]$pdh.AddEnglish("adp_ded", "\GPU Adapter Memory(*)\Dedicated Usage")
            [void]$pdh.AddEnglish("adp_shr", "\GPU Adapter Memory(*)\Shared Usage")
            $pdh.WarmupCollect()
        }

        $samplerRows = New-Object System.Collections.Generic.List[string]
        $samplerRows.Add("utc_ms,working_set_bytes,private_bytes,paged_bytes,virtual_bytes,peak_ws_bytes,private_ws_bytes,gpu_proc_dedicated_bytes,gpu_proc_shared_bytes,gpu_proc_total_bytes,gpu_adapter_dedicated_bytes,gpu_adapter_shared_bytes,proc_cpu_pct,sys_cpu_pct")

        $lastTraceSize = -1L
        $lastTraceGrowMs = $startUtcMs

        while (-not $proc.HasExited) {
            $nowMs = Get-UtcMsNow
            $elapsedSec = ($nowMs - $startUtcMs) / 1000.0
            if ($elapsedSec -ge $targetActiveSeconds) {
                break
            }

            try { $proc.Refresh() } catch {}
            $ws = [uint64]0; $priv = [uint64]0; $paged = [uint64]0; $virt = [uint64]0; $peakWs = [uint64]0; $privWs = [uint64]0
            if (-not $proc.HasExited) {
                $ws = [uint64]$proc.WorkingSet64
                $priv = [uint64]$proc.PrivateMemorySize64
                $paged = [uint64]$proc.PagedMemorySize64
                $virt = [uint64]$proc.VirtualMemorySize64
                $peakWs = [uint64]$proc.PeakWorkingSet64
                if ($ProbeLoaded) {
                    $snap = [NativisWinProbe]::ReadProcessMemory($proc.Id)
                    if ($snap.Ok) {
                        $ws = $snap.WorkingSet
                        $priv = $snap.PrivateBytes
                        $privWs = $snap.PrivateWorkingSet
                        $peakWs = $snap.PeakWorkingSet
                    }
                }
            }

            $procCpuPct = ""
            try {
                $curCpu = $proc.TotalProcessorTime.TotalMilliseconds
                if ($null -ne $lastProcCpu -and ($nowMs - $lastCpuSampleMs) -gt 0) {
                    $dt = ($nowMs - $lastCpuSampleMs)
                    $pct = (($curCpu - $lastProcCpu) / ($dt * [Math]::Max(1, $logicalCpus))) * 100.0
                    $procCpuPct = [Math]::Round($pct, 3).ToString([System.Globalization.CultureInfo]::InvariantCulture)
                }
                $lastProcCpu = $curCpu
                $lastCpuSampleMs = $nowMs
            } catch {}

            $gpuDed = ""; $gpuShr = ""; $gpuTot = ""; $adpDed = ""; $adpShr = ""; $sysCpu = ""
            if ($null -ne $pdh) {
                $vals = $pdh.Collect()
                if ($vals.ContainsKey("gpu_ded")) { $gpuDed = [uint64]$vals["gpu_ded"] }
                if ($vals.ContainsKey("gpu_shr")) { $gpuShr = [uint64]$vals["gpu_shr"] }
                if ($vals.ContainsKey("gpu_tot")) { $gpuTot = [uint64]$vals["gpu_tot"] }
                if ($vals.ContainsKey("adp_ded")) { $adpDed = [uint64]$vals["adp_ded"] }
                if ($vals.ContainsKey("adp_shr")) { $adpShr = [uint64]$vals["adp_shr"] }
                if ($vals.ContainsKey("sys_cpu")) { $sysCpu = [Math]::Round($vals["sys_cpu"], 3).ToString([System.Globalization.CultureInfo]::InvariantCulture) }
            }

            $samplerRows.Add(("{0},{1},{2},{3},{4},{5},{6},{7},{8},{9},{10},{11},{12},{13}" -f $nowMs, $ws, $priv, $paged, $virt, $peakWs, $privWs, $gpuDed, $gpuShr, $gpuTot, $adpDed, $adpShr, $procCpuPct, $sysCpu))

            # Checkpoints for VirtualQueryEx + hang detection
            if (Test-Path -LiteralPath $tracePath) {
                $tLen = (Get-Item -LiteralPath $tracePath).Length
                if ($tLen -gt $lastTraceSize) {
                    $lastTraceSize = $tLen
                    $lastTraceGrowMs = $nowMs
                } elseif ((($nowMs - $lastTraceGrowMs) / 1000.0) -ge $MaxSilenceSec -and $elapsedSec -ge 5.0) {
                    $hangDetected = $true
                }

                if ((-not $openRegDumped) -and $tLen -gt 200) {
                    $openRegDumped = $true
                    $baselineAfterOpen = $priv
                    if ($ProbeLoaded) {
                        $errStr = ""
                        $rows = [NativisWinProbe]::DumpTopRegions($proc.Id, 10, [ref]$errStr)
                        $csv = @("kind,base_addr_hex,size_bytes,state_hex,type_hex,protect_hex")
                        foreach ($r in $rows) { $csv += ("{0},0x{1:X},{2},0x{3:X},0x{4:X},0x{5:X}" -f $r.Kind, $r.BaseAddr, $r.SizeBytes, $r.State, $r.Type, $r.Protect) }
                        Set-Content -LiteralPath (Join-Path $runDir "regions-open.csv") -Value $csv -Encoding ASCII
                    }
                }
            }

            if ((-not $steadyRegDumped) -and $elapsedSec -ge ($WarmupSec + ($DurationSec / 2.0))) {
                $steadyRegDumped = $true
                if ($ProbeLoaded -and (-not $proc.HasExited)) {
                    $errStr = ""
                    $rows = [NativisWinProbe]::DumpTopRegions($proc.Id, 10, [ref]$errStr)
                    $csv = @("kind,base_addr_hex,size_bytes,state_hex,type_hex,protect_hex")
                    foreach ($r in $rows) { $csv += ("{0},0x{1:X},{2},0x{3:X},0x{4:X},0x{5:X}" -f $r.Kind, $r.BaseAddr, $r.SizeBytes, $r.State, $r.Type, $r.Protect) }
                    Set-Content -LiteralPath (Join-Path $runDir "regions-steady.csv") -Value $csv -Encoding ASCII
                }
                if ($null -ne $vmmapCmd -and (-not $proc.HasExited)) {
                    try {
                        & $vmmapCmd.Source -p $proc.Id (Join-Path $runDir "vmmap-steady.mmp") -accepteula 2>$null | Out-Null
                    } catch {}
                }
            }

            Start-Sleep -Milliseconds $SampleIntervalMs
        }

        # Pre-stop close checkpoint
        if (-not $closeRegDumped -and $ProbeLoaded -and (-not $proc.HasExited)) {
            $closeRegDumped = $true
            $errStr = ""
            $rows = [NativisWinProbe]::DumpTopRegions($proc.Id, 10, [ref]$errStr)
            $csv = @("kind,base_addr_hex,size_bytes,state_hex,type_hex,protect_hex")
            foreach ($r in $rows) { $csv += ("{0},0x{1:X},{2},0x{3:X},0x{4:X},0x{5:X}" -f $r.Kind, $r.BaseAddr, $r.SizeBytes, $r.State, $r.Type, $r.Protect) }
            Set-Content -LiteralPath (Join-Path $runDir "regions-close.csv") -Value $csv -Encoding ASCII
        }

        # Gracefully ask our launched process to close, then terminate only our PID if needed
        if (-not $proc.HasExited) {
            # Restore env BEFORE running any nativis CLI: every invocation calls init_from_env() and
            # File::create()s NATIVIS_FRAME_TRACE, which would truncate this run's trace.
            foreach ($k in $envKeys) {
                [System.Environment]::SetEnvironmentVariable($k, $savedEnv[$k], "Process")
            }
            # Graceful shutdown over IPC so the trace writer flushes; force-kill only as fallback.
            try {
                [void](& $NativisExe stop 2>&1 | Out-String)
                [void]$proc.WaitForExit(8000)
            } catch {}
            if (-not $proc.HasExited) {
                try {
                    Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
                    [void]$proc.WaitForExit(3000)
                } catch {}
            }
        }
        $endUtcMs = Get-UtcMsNow
        $exitCode = $proc.ExitCode
        if ($null -ne $pdh) { $pdh.Dispose() }

        Set-Content -LiteralPath $samplerPath -Value $samplerRows -Encoding ASCII

        # Redact logs if requested
        if ($RedactActive) {
            foreach ($lf in @($stdoutPath, $stderrPath, $tracePath)) {
                if (Test-Path -LiteralPath $lf) {
                    $raw = Get-Content -LiteralPath $lf -Raw -ErrorAction SilentlyContinue
                    if ($null -ne $raw) {
                        Set-Content -LiteralPath $lf -Value (Protect-Text $raw) -Encoding ASCII
                    }
                }
            }
        }

        if ($etlActive) {
            try {
                & wpr -stop (Join-Path $runDir "trace.etl") | Out-Null
            } catch {}
        }

        # Query WER / Application Error / Display TDR (4101) in run window
        $startDt = [DateTimeOffset]::FromUnixTimeMilliseconds($startUtcMs).LocalDateTime.AddSeconds(-2)
        $endDt = [DateTimeOffset]::FromUnixTimeMilliseconds($endUtcMs).LocalDateTime.AddSeconds(2)
        $winEvents = @()
        try {
            $appEv = Get-WinEvent -FilterHashtable @{ LogName = "Application"; StartTime = $startDt; EndTime = $endDt } -ErrorAction SilentlyContinue |
                Where-Object { $_.ProviderName -in @("Application Error", "Windows Error Reporting") }
            foreach ($ev in $appEv) {
                $winEvents += @{
                    time = $ev.TimeCreated.ToString("o")
                    log = "Application"
                    provider = $ev.ProviderName
                    id = $ev.Id
                    message = (Protect-Text ([string]$ev.Message))
                }
            }
        } catch {}
        try {
            $sysEv = Get-WinEvent -FilterHashtable @{ LogName = "System"; ProviderName = "Display"; Id = 4101; StartTime = $startDt; EndTime = $endDt } -ErrorAction SilentlyContinue
            foreach ($ev in $sysEv) {
                $winEvents += @{
                    time = $ev.TimeCreated.ToString("o")
                    log = "System"
                    provider = $ev.ProviderName
                    id = $ev.Id
                    message = (Protect-Text ([string]$ev.Message))
                }
            }
        } catch {}
        Set-Content -LiteralPath $eventsPath -Value ($winEvents | ConvertTo-Json -Depth 4) -Encoding ASCII
    } finally {
        foreach ($k in $envKeys) {
            [System.Environment]::SetEnvironmentVariable($k, $savedEnv[$k], "Process")
        }
        if ($null -ne $proc -and (-not $proc.HasExited)) {
            try { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue } catch {}
        }
        [void](Stop-NativisDaemon -Exe $NativisExe)
    }

    # Validity of the launch itself: IPC hand-off or early exit means nothing was measured.
    $invalidReason = ""
    if (Test-Path -LiteralPath $stdoutPath) {
        $outTxt = Get-Content -LiteralPath $stdoutPath -Raw -ErrorAction SilentlyContinue
        if ($null -ne $outTxt -and $outTxt -match "Daemon is already running") {
            $invalidReason = "ipc_handoff_to_existing_daemon"
        }
    }
    if ($invalidReason -eq "" -and $hangDetected) { $invalidReason = "hang_detected" }
    if ($invalidReason -eq "" -and (($endUtcMs - $startUtcMs) / 1000.0) -lt ($targetActiveSeconds - 1)) {
        $invalidReason = "process_exited_early"
    }
    if ($invalidReason -ne "") {
        Write-Warning ("Run {0} INVALID: {1}" -f $tag, $invalidReason)
    }

    $meta = @{
        run_dir = [System.IO.Path]::GetFileName($runDir)
        run_index = $runIndex
        round = $item.round
        clip_name = [System.IO.Path]::GetFileName($clipResolved)
        env = @{
            NATIVIS_VIDEO_DOWNSCALE = $item.downscale
            NATIVIS_D3D11_ZERO_COPY = $item.zero_copy
            NATIVIS_D3D11_GPU_PREFERENCE = $item.gpu_pref
            NATIVIS_FRAME_TRACE_OS_INTERVAL = [string]$OsSampleInterval
        }
        warmup_sec = $WarmupSec
        duration_sec = $DurationSec
        start_utc_ms = $startUtcMs
        end_utc_ms = $endUtcMs
        elapsed_sec = [Math]::Round(($endUtcMs - $startUtcMs) / 1000.0, 2)
        exit_code = $exitCode
        hang_detected = $hangDetected
        baseline_after_open_private_bytes = $baselineAfterOpen
        invalid_reason = $invalidReason
    }
    Set-Content -LiteralPath $metaPath -Value ($meta | ConvertTo-Json -Depth 4) -Encoding ASCII
    $runRecords += $meta

    if ($runIndex -lt $arr.Length -and $CooldownSec -gt 0) {
        Start-Sleep -Seconds $CooldownSec
    }
}

# --- Write run-manifest.json ---
$manifest = @{
    schema = 1
    created_utc = [DateTimeOffset]::UtcNow.ToString("o")
    redacted = $RedactActive
    exe = @{
        path = (Protect-Text $NativisExe)
        sha256 = (Get-FileSha256 $NativisExe)
        version_stdout = $exeVer
        dlls = $dllList
    }
    clips = $clipManifest
    matrix_params = @{
        repeats = $Repeats
        warmup_sec = $WarmupSec
        duration_sec = $DurationSec
        cooldown_sec = $CooldownSec
        sample_interval_ms = $SampleIntervalMs
        os_sample_interval = $OsSampleInterval
        downscale_modes = $DownscaleModes
        zero_copy_modes = $ZeroCopyModes
        gpu_preferences = $GpuPreferences
    }
    runs = $runRecords
}
Set-Content -LiteralPath (Join-Path $OutDir "run-manifest.json") -Value ($manifest | ConvertTo-Json -Depth 6) -Encoding ASCII

# --- Run analyzer if present alongside this script ---
$analyzerPath = Join-Path $PSScriptRoot "win-evidence-analyze.ps1"
if (Test-Path -LiteralPath $analyzerPath) {
    Write-Host "Running win-evidence-analyze.ps1..."
    & $analyzerPath -EvidenceDir $OutDir -WarmupSec $WarmupSec
}

# --- Generate SHA256SUMS + ZIP ---
$sumLines = New-Object System.Collections.Generic.List[string]
$allFiles = Get-ChildItem -LiteralPath $OutDir -Recurse -File | Sort-Object FullName
foreach ($f in $allFiles) {
    if ($f.Name -eq "SHA256SUMS") { continue }
    $rel = $f.FullName.Substring($OutDir.Length + 1).Replace('\', '/')
    $h = Get-FileSha256 $f.FullName
    $sumLines.Add("$h  $rel")
}
Set-Content -LiteralPath (Join-Path $OutDir "SHA256SUMS") -Value $sumLines -Encoding ASCII

$zipPath = $OutDir + ".zip"
if (Test-Path -LiteralPath $zipPath) { Remove-Item -LiteralPath $zipPath -Force }
Compress-Archive -Path (Join-Path $OutDir "*") -DestinationPath $zipPath -CompressionLevel Optimal

Write-Host ""
Write-Host "Evidence collection complete:"
Write-Host "  Folder: $OutDir"
Write-Host "  Zip:    $zipPath"
Write-Host "  Runs:   $($runRecords.Count)"
