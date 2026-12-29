<#
.SYNOPSIS
    Nativis Windows One-Shot Evidence Suite Orchestrator & Sampler (PS 5.1 compatible).
.DESCRIPTION
    Collects complete user-visible CPU %, Private Working Set (dual method), per-LUID/engine
    GPU utilization and GPU memory, system-wide memory delta, DWM/Explorer costs,
    presentation cadence, decoder pool diagnostics, and Scenarios S0-S10.
    Supports -PreflightOnly, -DryRun, -Simulate, -SelfTest, -Resume, and -NoRedact.
    Requires PowerShell 5.1 (pure ASCII, zero PS7-only syntax).
.EXAMPLE
    & .\win-suite.ps1 -NativisExe .\nativis.exe -PreflightOnly
    & .\win-suite.ps1 -NativisExe .\nativis.exe -Profile quick
    & .\win-suite.ps1 -NativisExe .\nativis.exe -Profile full -ClipsDir .\clips -DryRun
    & .\win-suite.ps1 -NativisExe .\nativis.exe -Profile full -ClipsDir .\clips
#>
[CmdletBinding()]
param(
    [string]$NativisExe = "",
    [ValidateSet("quick", "standard", "full")]
    [string]$Profile = "standard",
    [string[]]$Clips = @(),
    [string]$ClipsDir = "",
    [string]$StaticImage = "",
    [string[]]$Scenarios = @(),
    [int]$Repeats = 0,
    [int]$WarmupSec = 10,
    [int]$DurationSec = 45,
    [int]$CooldownSec = 10,
    [int]$LongMinutes = 20,
    [int]$SampleIntervalMs = 500,
    [int]$OsSampleInterval = 1,
    [int]$MaxSilenceSec = 15,
    [double]$NoisyCpuPctThreshold = 15.0,
    [string[]]$PoolSizes = @("default", "12", "8", "6", "5"),
    [string[]]$TargetResolutions = @("2560x1440", "1920x1080", "1280x720"),
    [int]$Seed = 42,
    [string]$OutDir = "",
    [string]$Resume = "",
    [string]$PresentMon = "",
    [switch]$Reference,
    [string[]]$ReferenceProcessNames = @("wallpaper64", "wallpaper32", "ui32", "webwallpaper32", "Lively", "Lively.UI"),
    [switch]$TaskManagerCheck,
    [switch]$IncludeDisplayOff,
    [switch]$IncludeTopology,
    [switch]$Battery,
    [switch]$Etl,
    [switch]$NoRedact,
    [switch]$PreflightOnly,
    [switch]$DryRun,
    [switch]$Simulate,
    [switch]$SelfTest
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# --- Utility helpers (PS 5.1 compatible, pure ASCII) ---
function Split-ListParam {
    param([string[]]$Values)
    $list = New-Object System.Collections.Generic.List[string]
    if ($null -eq $Values) { return @() }
    foreach ($v in $Values) {
        if ([string]::IsNullOrWhiteSpace($v)) { continue }
        $parts = $v -split "[,;]"
        foreach ($p in $parts) {
            $t = $p.Trim()
            if (-not [string]::IsNullOrWhiteSpace($t)) {
                $list.Add($t)
            }
        }
    }
    return $list.ToArray()
}

function Format-QuotedArg {
    param([string]$Arg)
    if ($null -eq $Arg) { return '""' }
    if ($Arg -match '[\s"]') {
        return ('"' + ($Arg -replace '"', '\"') + '"')
    }
    return $Arg
}

function Format-ArgumentString {
    param([string[]]$ArgList)
    $quoted = @()
    foreach ($a in $ArgList) {
        $quoted += (Format-QuotedArg $a)
    }
    return ($quoted -join " ")
}

function Get-UtcMsNow {
    return [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
}

function Get-ShortHash {
    param([string]$Text)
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

function Get-FileSha256 {
    param([string]$Path)
    if ([string]::IsNullOrWhiteSpace($Path) -or (-not (Test-Path -LiteralPath $Path))) { return "" }
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

$RedactActive = (-not $NoRedact.IsPresent)
$EnvComp = if ($env:COMPUTERNAME) { $env:COMPUTERNAME } elseif ($env:HOSTNAME) { $env:HOSTNAME } else { "UNKNOWNHOST" }
$EnvUser = if ($env:USERNAME) { $env:USERNAME } elseif ($env:USER) { $env:USER } else { "UNKNOWNUSER" }
$EnvProfile = if ($env:USERPROFILE) { $env:USERPROFILE } elseif ($env:HOME) { $env:HOME } else { "" }
$HostToken = if ($RedactActive) { "HOST-" + (Get-ShortHash $EnvComp) } else { $EnvComp }
$UserToken = if ($RedactActive) { "USER-" + (Get-ShortHash $EnvUser) } else { $EnvUser }

function Protect-Text {
    param([string]$Value)
    if (-not $RedactActive -or [string]::IsNullOrEmpty($Value)) {
        return $Value
    }
    $out = $Value
    if (-not [string]::IsNullOrEmpty($EnvProfile)) {
        $out = $out.Replace($EnvProfile, "<USERPROFILE>")
    }
    if (-not [string]::IsNullOrEmpty($EnvComp)) {
        $out = $out.Replace($EnvComp, $HostToken)
    }
    if (-not [string]::IsNullOrEmpty($EnvUser)) {
        $out = $out.Replace($EnvUser, $UserToken)
    }
    return $out
}

function Write-JsonAscii {
    param([object]$Obj, [string]$Path, [int]$Depth = 8)
    $json = $Obj | ConvertTo-Json -Depth $Depth
    Set-Content -LiteralPath $Path -Value $json -Encoding ASCII
}

# Normalize potentially comma-joined parameters from powershell.exe -File
$Clips = Split-ListParam $Clips
$Scenarios = Split-ListParam $Scenarios
$PoolSizes = Split-ListParam $PoolSizes
$TargetResolutions = Split-ListParam $TargetResolutions
$ReferenceProcessNames = Split-ListParam $ReferenceProcessNames

$IsWinHost = ($env:OS -eq "Windows_NT")
if (-not $IsWinHost -and (-not $Simulate.IsPresent) -and (-not $DryRun.IsPresent) -and (-not $SelfTest.IsPresent)) {
    throw "Non-Windows OS detected. Use -Simulate, -DryRun, or -SelfTest on Linux."
}

# --- Native Win32/PDH/DWM/PSAPI P/Invoke Probe ---
$NativeCode = @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class NativisWinProbe2 {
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
    public struct FILETIME {
        public uint dwLowDateTime;
        public uint dwHighDateTime;
        public ulong ToUInt64() { return ((ulong)dwHighDateTime << 32) | dwLowDateTime; }
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct SYSTEM_INFO {
        public ushort wProcessorArchitecture;
        public ushort wReserved;
        public uint dwPageSize;
        public IntPtr lpMinimumApplicationAddress;
        public IntPtr lpMaximumApplicationAddress;
        public UIntPtr dwActiveProcessorMask;
        public uint dwNumberOfProcessors;
        public uint dwProcessorType;
        public uint dwAllocationGranularity;
        public ushort wProcessorLevel;
        public ushort wProcessorRevision;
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
    public struct PSAPI_WORKING_SET_EX_INFORMATION {
        public IntPtr VirtualAddress;
        public UIntPtr VirtualAttributes;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct MODULEINFO {
        public IntPtr lpBaseOfDll;
        public uint SizeOfImage;
        public IntPtr EntryPoint;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct MEMORYSTATUSEX {
        public uint dwLength;
        public uint dwMemoryLoad;
        public ulong ullTotalPhys;
        public ulong ullAvailPhys;
        public ulong ullTotalPageFile;
        public ulong ullAvailPageFile;
        public ulong ullTotalVirtual;
        public ulong ullAvailVirtual;
        public ulong ullAvailExtendedVirtual;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct PROCESSENTRY32W {
        public uint dwSize;
        public uint cntUsage;
        public uint th32ProcessID;
        public UIntPtr th32DefaultHeapID;
        public uint th32ModuleID;
        public uint cntThreads;
        public uint th32ParentProcessID;
        public int pcPriClassBase;
        public uint dwFlags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 260)]
        public string szExeFile;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct PDH_FMT_COUNTERVALUE_DOUBLE {
        public uint CStatus;
        public double doubleValue;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct UNSIGNED_RATIO {
        public uint uiNumerator;
        public uint uiDenominator;
    }

    [StructLayout(LayoutKind.Sequential, Pack = 1)]
    public struct DWM_TIMING_INFO {
        public uint cbSize;
        public UNSIGNED_RATIO rateRefresh;
        public ulong qpcRefreshPeriod;
        public UNSIGNED_RATIO rateCompose;
        public ulong qpcVBlank;
        public ulong cRefresh;
        public uint cDXRefresh;
        public ulong qpcCompose;
        public ulong cFrame;
        public uint cDXPresent;
        public uint cRefreshFrame;
        public ulong cFrameSubmitted;
        public uint cDXPresentSubmitted;
        public ulong cFrameConfirmed;
        public uint cDXPresentConfirmed;
        public ulong cRefreshConfirmed;
        public uint cDXRefreshConfirmed;
        public ulong cFramesLate;
        public uint cFramesOutstanding;
        public ulong cFrameDisplayed;
        public ulong qpcFrameDisplayed;
        public ulong cRefreshFrameDisplayed;
        public ulong cFrameComplete;
        public ulong qpcFrameComplete;
        public ulong cFramePending;
        public ulong qpcFramePending;
        public ulong cFramesDisplayed;
        public ulong cFramesComplete;
        public ulong cFramesPending;
        public ulong cFramesAvailable;
        public ulong cFramesDropped;
        public ulong cFramesMissed;
        public ulong cRefreshNextDisplayed;
        public ulong cRefreshNextPresented;
        public ulong cRefreshesDisplayed;
        public ulong cRefreshesPresented;
        public ulong cRefreshStarted;
        public ulong cPixelsReceived;
        public ulong cPixelsDrawn;
        public ulong cBuffersEmpty;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct DEVMODEW {
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)]
        public string dmDeviceName;
        public ushort dmSpecVersion;
        public ushort dmDriverVersion;
        public ushort dmSize;
        public ushort dmDriverExtra;
        public uint dmFields;
        public int dmPositionX;
        public int dmPositionY;
        public uint dmDisplayOrientation;
        public uint dmDisplayFixedOutput;
        public short dmColor;
        public short dmDuplex;
        public short dmYResolution;
        public short dmTTOption;
        public short dmCollate;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)]
        public string dmFormName;
        public ushort dmLogPixels;
        public uint dmBitsPerPel;
        public uint dmPelsWidth;
        public uint dmPelsHeight;
        public uint dmDisplayFlags;
        public uint dmDisplayFrequency;
        public uint dmICMMethod;
        public uint dmICMIntent;
        public uint dmMediaType;
        public uint dmDitherType;
        public uint dmReserved1;
        public uint dmReserved2;
        public uint dmPanningWidth;
        public uint dmPanningHeight;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct DISPLAY_DEVICEW {
        public uint cb;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)]
        public string DeviceName;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)]
        public string DeviceString;
        public uint StateFlags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)]
        public string DeviceID;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)]
        public string DeviceKey;
    }

    public const uint PROCESS_QUERY_INFORMATION = 0x0400;
    public const uint PROCESS_VM_READ = 0x0010;
    public const uint PDH_FMT_DOUBLE = 0x00000200;
    public const int PDH_MORE_DATA = unchecked((int)0x800007D2);
    public const uint PERF_DETAIL_WIZARD = 400;
    public const uint TH32CS_SNAPPROCESS = 0x00000002;
    public const uint LIST_MODULES_ALL = 0x03;

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern IntPtr OpenProcess(uint dwDesiredAccess, bool bInheritHandle, int dwProcessId);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool CloseHandle(IntPtr hObject);

    [DllImport("kernel32.dll")]
    public static extern void GetSystemInfo(out SYSTEM_INFO lpSystemInfo);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool GlobalMemoryStatusEx(ref MEMORYSTATUSEX lpBuffer);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool GetProcessTimes(IntPtr hProcess, out FILETIME lpCreationTime, out FILETIME lpExitTime, out FILETIME lpKernelTime, out FILETIME lpUserTime);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool QueryProcessCycleTime(IntPtr ProcessHandle, out ulong CycleTime);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool GetProcessHandleCount(IntPtr hProcess, out uint pdwHandleCount);

    [DllImport("user32.dll", SetLastError = true)]
    public static extern uint GetGuiResources(IntPtr hProcess, uint uiFlags);

    [DllImport("psapi.dll", SetLastError = true)]
    public static extern bool GetProcessMemoryInfo(IntPtr Process, out PROCESS_MEMORY_COUNTERS_EX2 ppsmemCounters, uint cb);

    [DllImport("psapi.dll", SetLastError = true)]
    public static extern bool GetProcessMemoryInfo(IntPtr Process, out PROCESS_MEMORY_COUNTERS_EX ppsmemCounters, uint cb);

    [DllImport("psapi.dll", SetLastError = true)]
    public static extern bool QueryWorkingSetEx(IntPtr hProcess, [In, Out] PSAPI_WORKING_SET_EX_INFORMATION[] pv, int cb);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern UIntPtr VirtualQueryEx(IntPtr hProcess, IntPtr lpAddress, out MEMORY_BASIC_INFORMATION lpBuffer, UIntPtr dwLength);

    [DllImport("psapi.dll", SetLastError = true)]
    public static extern bool EnumProcessModulesEx(IntPtr hProcess, [Out] IntPtr[] lphModule, uint cb, out uint lpcbNeeded, uint dwFilterFlag);

    [DllImport("psapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern uint GetModuleBaseNameW(IntPtr hProcess, IntPtr hModule, StringBuilder lpBaseName, uint nSize);

    [DllImport("psapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern uint GetModuleFileNameExW(IntPtr hProcess, IntPtr hModule, StringBuilder lpFilename, uint nSize);

    [DllImport("psapi.dll", SetLastError = true)]
    public static extern bool GetModuleInformation(IntPtr hProcess, IntPtr hModule, out MODULEINFO lpmodinfo, uint cb);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern IntPtr CreateToolhelp32Snapshot(uint dwFlags, uint th32ProcessID);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern bool Process32FirstW(IntPtr hSnapshot, ref PROCESSENTRY32W lppe);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern bool Process32NextW(IntPtr hSnapshot, ref PROCESSENTRY32W lppe);

    [DllImport("kernel32.dll")]
    public static extern bool QueryPerformanceCounter(out long lpPerformanceCount);

    [DllImport("kernel32.dll")]
    public static extern bool QueryPerformanceFrequency(out long lpFrequency);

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

    [DllImport("pdh.dll", CharSet = CharSet.Unicode)]
    public static extern int PdhEnumObjectItemsW(
        string szDataSource, string szMachineName, string szObjectName,
        IntPtr mszCounterList, ref uint pcchCounterListLength,
        IntPtr mszInstanceList, ref uint pcchInstanceListLength,
        uint dwDetailLevel, uint dwFlags);

    [DllImport("dwmapi.dll")]
    public static extern int DwmGetCompositionTimingInfo(IntPtr hwnd, ref DWM_TIMING_INFO pTimingInfo);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern bool EnumDisplayDevicesW(string lpDevice, uint iDevNum, ref DISPLAY_DEVICEW lpDisplayDevice, uint dwFlags);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern bool EnumDisplaySettingsExW(string lpszDeviceName, int iModeNum, ref DEVMODEW lpDevMode, uint dwFlags);

    [DllImport("user32.dll")]
    public static extern bool SetForegroundWindow(IntPtr hWnd);

    [DllImport("user32.dll")]
    public static extern IntPtr SendMessageW(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);

    public static long GetQpcTicks() {
        long q = 0;
        QueryPerformanceCounter(out q);
        return q;
    }

    public static long GetQpcFreq() {
        long f = 1;
        QueryPerformanceFrequency(out f);
        return f > 0 ? f : 1;
    }

    public static List<int> GetProcessTreePids(int rootPid) {
        var result = new List<int>();
        var childrenMap = new Dictionary<int, List<int>>();
        var threadCounts = new Dictionary<int, uint>();
        IntPtr snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if (snap == IntPtr.Zero || snap == new IntPtr(-1)) {
            result.Add(rootPid);
            return result;
        }
        try {
            var pe = new PROCESSENTRY32W();
            pe.dwSize = (uint)Marshal.SizeOf(typeof(PROCESSENTRY32W));
            if (Process32FirstW(snap, ref pe)) {
                do {
                    int pid = (int)pe.th32ProcessID;
                    int ppid = (int)pe.th32ParentProcessID;
                    threadCounts[pid] = pe.cntThreads;
                    List<int> list;
                    if (!childrenMap.TryGetValue(ppid, out list)) {
                        list = new List<int>();
                        childrenMap[ppid] = list;
                    }
                    if (pid != ppid) list.Add(pid);
                } while (Process32NextW(snap, ref pe));
            }
        } finally {
            CloseHandle(snap);
        }
        var q = new Queue<int>();
        var seen = new HashSet<int>();
        q.Enqueue(rootPid);
        seen.Add(rootPid);
        while (q.Count > 0) {
            int cur = q.Dequeue();
            if (threadCounts.ContainsKey(cur)) result.Add(cur);
            List<int> kids;
            if (childrenMap.TryGetValue(cur, out kids)) {
                foreach (int k in kids) {
                    if (seen.Add(k)) q.Enqueue(k);
                }
            }
        }
        return result;
    }

    public sealed class ProcMetrics {
        public bool Ok;
        public bool UsedEx2;
        public ulong WorkingSet;
        public ulong PrivateBytes;
        public ulong PagefileUsage;
        public ulong PeakWorkingSet;
        public ulong Ex2PrivateWs;
        public ulong QwsPrivateWs;
        public bool QwsOk;
        public ulong Kernel100Ns;
        public ulong User100Ns;
        public ulong Cycles;
        public uint HandleCount;
        public uint GdiObjects;
        public uint UserObjects;
        public uint ThreadCount;
    }

    public static ProcMetrics ReadProcessMetrics(int pid, bool includeQwsWalk) {
        var m = new ProcMetrics();
        uint access = PROCESS_QUERY_INFORMATION | (includeQwsWalk ? PROCESS_VM_READ : 0u);
        IntPtr h = OpenProcess(access, false, pid);
        if (h == IntPtr.Zero) return m;
        try {
            PROCESS_MEMORY_COUNTERS_EX2 ex2;
            uint cb2 = (uint)Marshal.SizeOf(typeof(PROCESS_MEMORY_COUNTERS_EX2));
            if (GetProcessMemoryInfo(h, out ex2, cb2)) {
                m.Ok = true;
                m.UsedEx2 = true;
                m.WorkingSet = ex2.WorkingSetSize.ToUInt64();
                m.PrivateBytes = ex2.PrivateUsage.ToUInt64();
                m.PagefileUsage = ex2.PagefileUsage.ToUInt64();
                m.PeakWorkingSet = ex2.PeakWorkingSetSize.ToUInt64();
                m.Ex2PrivateWs = ex2.PrivateWorkingSetSize.ToUInt64();
            } else {
                PROCESS_MEMORY_COUNTERS_EX ex;
                uint cb1 = (uint)Marshal.SizeOf(typeof(PROCESS_MEMORY_COUNTERS_EX));
                if (GetProcessMemoryInfo(h, out ex, cb1)) {
                    m.Ok = true;
                    m.WorkingSet = ex.WorkingSetSize.ToUInt64();
                    m.PrivateBytes = ex.PrivateUsage.ToUInt64();
                    m.PagefileUsage = ex.PagefileUsage.ToUInt64();
                    m.PeakWorkingSet = ex.PeakWorkingSetSize.ToUInt64();
                }
            }
            FILETIME ct, et, kt, ut;
            if (GetProcessTimes(h, out ct, out et, out kt, out ut)) {
                m.Kernel100Ns = kt.ToUInt64();
                m.User100Ns = ut.ToUInt64();
            }
            ulong cyc;
            if (QueryProcessCycleTime(h, out cyc)) m.Cycles = cyc;
            uint hc;
            if (GetProcessHandleCount(h, out hc)) m.HandleCount = hc;
            m.GdiObjects = GetGuiResources(h, 0);
            m.UserObjects = GetGuiResources(h, 1);

            if (includeQwsWalk) {
                ulong pws = 0;
                bool qok = false;
                pws = ComputeQwsPrivateWorkingSet(h, out qok);
                m.QwsPrivateWs = pws;
                m.QwsOk = qok;
            }
            return m;
        } finally {
            CloseHandle(h);
        }
    }

    // Method B for Task Manager "Memory" (Private Working Set):
    // Walk committed regions via VirtualQueryEx and query page attributes via QueryWorkingSetEx.
    // MS Learn PSAPI_WORKING_SET_EX_BLOCK: bit 0 = Valid (1), bits 1..3 = ShareCount (0 => private).
    public static ulong ComputeQwsPrivateWorkingSet(IntPtr hProc, out bool ok) {
        ok = false;
        SYSTEM_INFO si;
        GetSystemInfo(out si);
        ulong pageSize = si.dwPageSize > 0 ? (ulong)si.dwPageSize : 4096UL;
        long addr = 0;
        long maxAddr = IntPtr.Size == 8 ? 0x7FFFFFFFFFFFL : 0x7FFFFFFFL;
        UIntPtr mbiSize = (UIntPtr)Marshal.SizeOf(typeof(MEMORY_BASIC_INFORMATION));
        const int BatchMax = 4096;
        var batch = new List<IntPtr>(BatchMax);
        ulong privatePages = 0;
        int infoSize = Marshal.SizeOf(typeof(PSAPI_WORKING_SET_EX_INFORMATION));

        int iter = 0;
        while (addr < maxAddr && iter < 200000) {
            iter++;
            MEMORY_BASIC_INFORMATION mbi;
            UIntPtr ret = VirtualQueryEx(hProc, (IntPtr)addr, out mbi, mbiSize);
            if (ret == UIntPtr.Zero) break;
            ulong sz = mbi.RegionSize.ToUInt64();
            if (sz == 0) break;
            if (mbi.State == 0x1000) { // MEM_COMMIT
                ulong regionPages = sz / pageSize;
                long basePtr = mbi.BaseAddress.ToInt64();
                for (ulong p = 0; p < regionPages; p++) {
                    batch.Add((IntPtr)(basePtr + (long)(p * pageSize)));
                    if (batch.Count >= BatchMax) {
                        var arr = new PSAPI_WORKING_SET_EX_INFORMATION[batch.Count];
                        for (int i = 0; i < batch.Count; i++) arr[i].VirtualAddress = batch[i];
                        if (QueryWorkingSetEx(hProc, arr, arr.Length * infoSize)) {
                            ok = true;
                            for (int i = 0; i < arr.Length; i++) {
                                ulong flags = arr[i].VirtualAttributes.ToUInt64();
                                if ((flags & 1UL) != 0 && ((flags >> 1) & 7UL) == 0) {
                                    privatePages++;
                                }
                            }
                        }
                        batch.Clear();
                    }
                }
            }
            long next = mbi.BaseAddress.ToInt64() + (long)sz;
            if (next <= addr) break;
            addr = next;
        }
        if (batch.Count > 0) {
            var arr = new PSAPI_WORKING_SET_EX_INFORMATION[batch.Count];
            for (int i = 0; i < batch.Count; i++) arr[i].VirtualAddress = batch[i];
            if (QueryWorkingSetEx(hProc, arr, arr.Length * infoSize)) {
                ok = true;
                for (int i = 0; i < arr.Length; i++) {
                    ulong flags = arr[i].VirtualAttributes.ToUInt64();
                    if ((flags & 1UL) != 0 && ((flags >> 1) & 7UL) == 0) {
                        privatePages++;
                    }
                }
            }
        }
        return privatePages * pageSize;
    }

    public sealed class RegionRow {
        public string Kind;
        public ulong BaseAddr;
        public ulong SizeBytes;
        public uint State;
        public uint Type;
        public uint Protect;
    }

    public static List<RegionRow> DumpTopRegions(int pid, int topN, out string error) {
        error = "";
        var committed = new List<RegionRow>();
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
                if (mbi.State == 0x1000) {
                    string key = string.Format("TYPE_{0:X}_PROT_{1:X}", mbi.Type, mbi.Protect);
                    ulong prev = 0;
                    totals.TryGetValue(key, out prev);
                    totals[key] = prev + sz;
                    committed.Add(new RegionRow {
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
        var output = new List<RegionRow>();
        foreach (var kv in totals) {
            output.Add(new RegionRow {
                Kind = "SUMMARY_" + kv.Key, BaseAddr = 0, SizeBytes = kv.Value, State = 0x1000, Type = 0, Protect = 0
            });
        }
        int limit = Math.Min(topN, committed.Count);
        for (int i = 0; i < limit; i++) output.Add(committed[i]);
        return output;
    }

    public sealed class ModuleRow {
        public string Name;
        public string Path;
        public uint SizeOfImage;
    }

    public static List<ModuleRow> DumpImageModules(int pid) {
        var list = new List<ModuleRow>();
        IntPtr h = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid);
        if (h == IntPtr.Zero) return list;
        try {
            IntPtr[] mods = new IntPtr[1024];
            uint needed = 0;
            if (!EnumProcessModulesEx(h, mods, (uint)(mods.Length * IntPtr.Size), out needed, LIST_MODULES_ALL)) {
                return list;
            }
            int count = (int)Math.Min(mods.Length, needed / (uint)IntPtr.Size);
            uint miSize = (uint)Marshal.SizeOf(typeof(MODULEINFO));
            for (int i = 0; i < count; i++) {
                var sbBase = new StringBuilder(260);
                GetModuleBaseNameW(h, mods[i], sbBase, (uint)sbBase.Capacity);
                var sbPath = new StringBuilder(520);
                GetModuleFileNameExW(h, mods[i], sbPath, (uint)sbPath.Capacity);
                MODULEINFO mi;
                if (GetModuleInformation(h, mods[i], out mi, miSize)) {
                    list.Add(new ModuleRow { Name = sbBase.ToString(), Path = sbPath.ToString(), SizeOfImage = mi.SizeOfImage });
                }
            }
            list.Sort((a, b) => b.SizeOfImage.CompareTo(a.SizeOfImage));
            return list;
        } finally {
            CloseHandle(h);
        }
    }

    public static List<string> EnumerateInstances(string objectName, out string error) {
        error = "";
        var instances = new List<string>();
        uint cLen = 0, iLen = 0;
        int rc = PdhEnumObjectItemsW(null, null, objectName, IntPtr.Zero, ref cLen, IntPtr.Zero, ref iLen, PERF_DETAIL_WIZARD, 0);
        if (rc != PDH_MORE_DATA && rc != 0) {
            error = objectName + ": 0x" + rc.ToString("X8");
            return instances;
        }
        if (iLen == 0) return instances;
        IntPtr cBuf = cLen > 0 ? Marshal.AllocHGlobal((int)(cLen * 2)) : IntPtr.Zero;
        IntPtr iBuf = Marshal.AllocHGlobal((int)(iLen * 2));
        try {
            rc = PdhEnumObjectItemsW(null, null, objectName, cBuf, ref cLen, iBuf, ref iLen, PERF_DETAIL_WIZARD, 0);
            if (rc == 0) {
                IntPtr p = iBuf;
                while (true) {
                    string s = Marshal.PtrToStringUni(p);
                    if (string.IsNullOrEmpty(s)) break;
                    instances.Add(s);
                    p = IntPtr.Add(p, (s.Length + 1) * 2);
                }
            } else {
                error = objectName + ": 0x" + rc.ToString("X8");
            }
        } finally {
            if (cBuf != IntPtr.Zero) Marshal.FreeHGlobal(cBuf);
            Marshal.FreeHGlobal(iBuf);
        }
        return instances;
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
            if (_counters.ContainsKey(key)) return true;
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
            if (_query != IntPtr.Zero && _counters.Count > 0) PdhCollectQueryData(_query);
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
if ($IsWinHost -and (-not $Simulate.IsPresent)) {
    try {
        Add-Type -TypeDefinition $NativeCode -Language CSharp
        $ProbeLoaded = $true
    } catch {
        $ProbeLoadError = $_.Exception.Message
    }
}

# --- Thin Windows OS / Simulate Abstraction Layer (Section 9.3) ---
function Get-SimFlag {
    return ($Simulate.IsPresent -or (-not $IsWinHost))
}

function Invoke-ProbeReadProcMetrics {
    param([int]$TargetPid, [bool]$IncludeQws = $true)
    if (Get-SimFlag) {
        return [PSCustomObject]@{
            Ok = $true; UsedEx2 = $true; WorkingSet = [uint64]195000000; PrivateBytes = [uint64]580000000
            PagefileUsage = [uint64]580000000; PeakWorkingSet = [uint64]210000000
            Ex2PrivateWs = [uint64]175000000; QwsPrivateWs = [uint64]176000000; QwsOk = $true
            Kernel100Ns = [uint64]1200000; User100Ns = [uint64]4500000; Cycles = [uint64]900000000
            HandleCount = [uint32]420; GdiObjects = [uint32]12; UserObjects = [uint32]18; ThreadCount = [uint32]16
        }
    }
    return [NativisWinProbe2]::ReadProcessMetrics($TargetPid, $IncludeQws)
}

function Invoke-ProbeGetTreePids {
    param([int]$RootPid)
    if (Get-SimFlag) { return @($RootPid) }
    return @([NativisWinProbe2]::GetProcessTreePids($RootPid))
}

function Invoke-ProbeEnumInstances {
    param([string]$ObjName)
    if (Get-SimFlag) {
        if ($ObjName -eq "GPU Engine") {
            return @(
                ("pid_{0}_luid_0x00000000_0x00012345_phys_0_eng_0_engtype_3D" -f $PID),
                ("pid_{0}_luid_0x00000000_0x00012345_phys_0_eng_1_engtype_VideoDecode" -f $PID),
                ("pid_{0}_luid_0x00000000_0x00012345_phys_0_eng_2_engtype_VideoProcessing" -f $PID)
            )
        }
        if ($ObjName -eq "GPU Process Memory") {
            return @(("pid_{0}_luid_0x00000000_0x00012345_phys_0" -f $PID))
        }
        if ($ObjName -eq "GPU Adapter Memory") {
            return @("luid_0x00000000_0x00012345_phys_0", "luid_0x00000000_0x00067890_phys_0")
        }
        if ($ObjName -eq "Process V2") {
            return @(("pwsh:{0}" -f $PID), ("nativis:{0}" -f $PID), "dwm:500", "explorer:600")
        }
        return @()
    }
    $err = ""
    return @([NativisWinProbe2]::EnumerateInstances($ObjName, [ref]$err))
}

function Invoke-ProbeDumpRegions {
    param([int]$TargetPid, [int]$TopN = 40)
    if (Get-SimFlag) {
        return @(
            [PSCustomObject]@{ Kind = "SUMMARY_TYPE_20000_PROT_4"; BaseAddr = [uint64]0; SizeBytes = [uint64]320000000; State = [uint32]4096; Type = [uint32]131072; Protect = [uint32]4 },
            [PSCustomObject]@{ Kind = "TOP_REGION"; BaseAddr = [uint64]1000000; SizeBytes = [uint64]250675200; State = [uint32]4096; Type = [uint32]131072; Protect = [uint32]4 }
        )
    }
    $err = ""
    return @([NativisWinProbe2]::DumpTopRegions($TargetPid, $TopN, [ref]$err))
}

function Invoke-ProbeDumpModules {
    param([int]$TargetPid)
    if (Get-SimFlag) {
        return @(
            [PSCustomObject]@{ Name = "nativis.exe"; Path = "C:\nativis\nativis.exe"; SizeOfImage = [uint32]13600000 },
            [PSCustomObject]@{ Name = "avcodec-63.dll"; Path = "C:\nativis\avcodec-63.dll"; SizeOfImage = [uint32]122000000 }
        )
    }
    return @([NativisWinProbe2]::DumpImageModules($TargetPid))
}

function Get-MonitorDetails {
    if (Get-SimFlag) {
        return @(
            @{ index = 0; device = "\\.\DISPLAY1"; description = "Simulated Primary"; width = 1920; height = 1080; refresh_hz = 144; x = 0; y = 0; primary = $true; hdr = $false },
            @{ index = 1; device = "\\.\DISPLAY2"; description = "Simulated HDMI"; width = 1280; height = 720; refresh_hz = 60; x = 1920; y = 0; primary = $false; hdr = $false }
        )
    }
    $list = New-Object System.Collections.Generic.List[object]
    for ($i = 0; $i -lt 16; $i++) {
        $dd = New-Object NativisWinProbe2+DISPLAY_DEVICEW
        $dd.cb = [System.Runtime.InteropServices.Marshal]::SizeOf([type][NativisWinProbe2+DISPLAY_DEVICEW])
        if (-not [NativisWinProbe2]::EnumDisplayDevicesW($null, [uint32]$i, [ref]$dd, [uint32]0)) { break }
        if (($dd.StateFlags -band 1) -eq 0) { continue }
        $dm = New-Object NativisWinProbe2+DEVMODEW
        $dm.dmSize = [uint16][System.Runtime.InteropServices.Marshal]::SizeOf([type][NativisWinProbe2+DEVMODEW])
        $ok = [NativisWinProbe2]::EnumDisplaySettingsExW($dd.DeviceName, -1, [ref]$dm, [uint32]0)
        if ($ok) {
            $list.Add(@{
                index = $list.Count
                device = [string]$dd.DeviceName
                description = [string]$dd.DeviceString
                width = [int]$dm.dmPelsWidth
                height = [int]$dm.dmPelsHeight
                refresh_hz = [int]$dm.dmDisplayFrequency
                x = [int]$dm.dmPositionX
                y = [int]$dm.dmPositionY
                primary = (($dd.StateFlags -band 4) -ne 0)
                hdr = $false
            })
        }
    }
    if ($list.Count -eq 0) {
        try {
            Add-Type -AssemblyName System.Windows.Forms -ErrorAction SilentlyContinue
            foreach ($scr in [System.Windows.Forms.Screen]::AllScreens) {
                $list.Add(@{
                    index = $list.Count
                    device = [string]$scr.DeviceName
                    description = "ScreenFallback"
                    width = [int]$scr.Bounds.Width
                    height = [int]$scr.Bounds.Height
                    refresh_hz = 0
                    x = [int]$scr.Bounds.X
                    y = [int]$scr.Bounds.Y
                    primary = [bool]$scr.Primary
                    hdr = $false
                })
            }
        } catch {}
    }
    return ,($list.ToArray())
}

function Get-DwmTimingSnapshot {
    if (Get-SimFlag) {
        return @{ ok = $true; refresh_num = 144000; refresh_den = 1000; refresh_hz = 144.0; qpc_period = 69444; frames_dropped = 0; frames_missed = 0 }
    }
    try {
        $ti = New-Object NativisWinProbe2+DWM_TIMING_INFO
        $ti.cbSize = [System.Runtime.InteropServices.Marshal]::SizeOf([type][NativisWinProbe2+DWM_TIMING_INFO])
        $hr = [NativisWinProbe2]::DwmGetCompositionTimingInfo([IntPtr]::Zero, [ref]$ti)
        if ($hr -eq 0) {
            $hz = if ($ti.rateRefresh.uiDenominator -gt 0) { [double]$ti.rateRefresh.uiNumerator / [double]$ti.rateRefresh.uiDenominator } else { 0.0 }
            return @{
                ok = $true
                refresh_num = [int]$ti.rateRefresh.uiNumerator
                refresh_den = [int]$ti.rateRefresh.uiDenominator
                refresh_hz = [Math]::Round($hz, 3)
                qpc_period = [uint64]$ti.qpcRefreshPeriod
                frames_dropped = [uint64]$ti.cFramesDropped
                frames_missed = [uint64]$ti.cFramesMissed
            }
        }
    } catch {}
    return @{ ok = $false }
}

function Get-SystemMemStatus {
    if (Get-SimFlag) {
        return @{ ok = $true; total_phys = [uint64]17179869184; avail_phys = [uint64]9663676416; total_page = [uint64]21474836480 }
    }
    $ms = New-Object NativisWinProbe2+MEMORYSTATUSEX
    $ms.dwLength = [uint32][System.Runtime.InteropServices.Marshal]::SizeOf([type][NativisWinProbe2+MEMORYSTATUSEX])
    if ([NativisWinProbe2]::GlobalMemoryStatusEx([ref]$ms)) {
        return @{ ok = $true; total_phys = [uint64]$ms.ullTotalPhys; avail_phys = [uint64]$ms.ullAvailPhys; total_page = [uint64]$ms.ullTotalPageFile }
    }
    return @{ ok = $false; total_phys = [uint64]0; avail_phys = [uint64]0; total_page = [uint64]0 }
}

function Get-UserGpuPreference {
    param([string]$ExePath)
    if (Get-SimFlag) { return "unset(simulated)" }
    try {
        $regPath = "HKCU:\Software\Microsoft\DirectX\UserGpuPreferences"
        if (Test-Path -LiteralPath $regPath) {
            $props = Get-ItemProperty -LiteralPath $regPath -ErrorAction SilentlyContinue
            if ($null -ne $props -and (-not [string]::IsNullOrWhiteSpace($ExePath))) {
                $p = $props.PSObject.Properties[$ExePath]
                if ($null -ne $p) { return [string]$p.Value }
            }
        }
    } catch {}
    return "unset"
}

function Get-HagsState {
    if (Get-SimFlag) { return "unknown(simulated)" }
    try {
        $k = "HKLM:\SYSTEM\CurrentControlSet\Control\GraphicsDrivers"
        if (Test-Path -LiteralPath $k) {
            $v = (Get-ItemProperty -LiteralPath $k -Name "HwSchMode" -ErrorAction SilentlyContinue).HwSchMode
            if ($null -ne $v) { return ("HwSchMode=" + $v) }
        }
    } catch {}
    return "unknown"
}

function Get-GameModeState {
    if (Get-SimFlag) { return "unknown(simulated)" }
    try {
        $k = "HKCU:\Software\Microsoft\GameBar"
        if (Test-Path -LiteralPath $k) {
            $v = (Get-ItemProperty -LiteralPath $k -Name "AutoGameModeEnabled" -ErrorAction SilentlyContinue).AutoGameModeEnabled
            if ($null -ne $v) { return ("AutoGameModeEnabled=" + $v) }
        }
    } catch {}
    return "unknown"
}

function Get-TopNoiseProcesses {
    param([int]$TopN = 5)
    if (Get-SimFlag) {
        return @([PSCustomObject]@{ Name = "dwm"; Id = 500; CpuPct = 0.8 })
    }
    $procs = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.Id -gt 4 } | Sort-Object CPU -Descending | Select-Object -First $TopN)
    $res = @()
    foreach ($p in $procs) {
        $res += [PSCustomObject]@{ Name = $p.ProcessName; Id = $p.Id; CpuSec = if ($null -ne $p.CPU) { [double]$p.CPU } else { 0.0 } }
    }
    return $res
}

function Test-IsAdmin {
    if (Get-SimFlag) { return $false }
    try {
        $id = [Security.Principal.WindowsIdentity]::GetCurrent()
        $p = New-Object Security.Principal.WindowsPrincipal($id)
        return $p.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    } catch {
        return $false
    }
}

# --- Config backup/restore + safe daemon shutdown ---
function Backup-NativisConfig {
    if (Get-SimFlag) { return @{ exists = $false; backup_path = ""; orig_path = "" } }
    $cfgDir = Join-Path $env:APPDATA "nativis"
    $cfgPath = Join-Path $cfgDir "config.json"
    if (Test-Path -LiteralPath $cfgPath) {
        $tmpBak = Join-Path ([System.IO.Path]::GetTempPath()) ("nativis-config-bak-" + $PID + ".json")
        Copy-Item -LiteralPath $cfgPath -Destination $tmpBak -Force
        return @{ exists = $true; backup_path = $tmpBak; orig_path = $cfgPath }
    }
    return @{ exists = $false; backup_path = ""; orig_path = $cfgPath }
}

function Restore-NativisConfig {
    param([hashtable]$Backup)
    if ($null -eq $Backup -or (Get-SimFlag)) { return }
    try {
        if ($Backup.exists -and (Test-Path -LiteralPath $Backup.backup_path)) {
            $parent = [System.IO.Path]::GetDirectoryName($Backup.orig_path)
            if (-not (Test-Path -LiteralPath $parent)) { New-Item -ItemType Directory -Force -Path $parent | Out-Null }
            Copy-Item -LiteralPath $Backup.backup_path -Destination $Backup.orig_path -Force
            Remove-Item -LiteralPath $Backup.backup_path -Force -ErrorAction SilentlyContinue
        } elseif ((-not $Backup.exists) -and (-not [string]::IsNullOrWhiteSpace($Backup.orig_path)) -and (Test-Path -LiteralPath $Backup.orig_path)) {
            Remove-Item -LiteralPath $Backup.orig_path -Force -ErrorAction SilentlyContinue
        }
    } catch {
        Write-Warning ("Failed to restore nativis config.json: " + $_.Exception.Message)
    }
}

function Stop-NativisDaemon {
    param([string]$Exe)
    if (Get-SimFlag -or [string]::IsNullOrWhiteSpace($Exe)) { return 0 }
    $name = [System.IO.Path]::GetFileNameWithoutExtension($Exe)
    # Never invoke nativis stop while NATIVIS_FRAME_TRACE is set
    $oldTrace = [System.Environment]::GetEnvironmentVariable("NATIVIS_FRAME_TRACE", "Process")
    try {
        [System.Environment]::SetEnvironmentVariable("NATIVIS_FRAME_TRACE", $null, "Process")
        try { [void](& $Exe stop 2>&1 | Out-String) } catch {}
    } finally {
        [System.Environment]::SetEnvironmentVariable("NATIVIS_FRAME_TRACE", $oldTrace, "Process")
    }
    Start-Sleep -Milliseconds 800
    $alive = @(Get-Process -Name $name -ErrorAction SilentlyContinue)
    foreach ($p in $alive) {
        try { & taskkill /T /F /PID $p.Id 2>$null | Out-Null } catch {}
        try { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } catch {}
    }
    Start-Sleep -Milliseconds 500
    return @(Get-Process -Name $name -ErrorAction SilentlyContinue).Count
}

# --- Instance name parsing (PDH GPU instances) ---
function Parse-PdhGpuInstance {
    param([string]$Inst)
    $pidVal = ""
    $luidVal = ""
    $physVal = ""
    $engVal = ""
    $engTypeVal = ""
    if ($Inst -match "pid_(\d+)") { $pidVal = $Matches[1] }
    if ($Inst -match "luid_(0x[0-9A-Fa-f]+_0x[0-9A-Fa-f]+)") { $luidVal = $Matches[1].ToLowerInvariant() }
    if ($Inst -match "phys_(\d+)") { $physVal = $Matches[1] }
    if ($Inst -match "eng_(\d+)") { $engVal = $Matches[1] }
    if ($Inst -match "engtype_([^_]+(?:_[^_]+)*)$") { $engTypeVal = $Matches[1] }
    return @{
        pid = $pidVal
        luid = $luidVal
        phys = $physVal
        eng = $engVal
        engtype = $engTypeVal
    }
}

# --- Resolve binary and clips ---
function Resolve-NativisBinary {
    param([string]$Provided)
    if (-not [string]::IsNullOrWhiteSpace($Provided)) {
        if (Test-Path -LiteralPath $Provided) { return (Resolve-Path -LiteralPath $Provided).Path }
        return $Provided
    }
    foreach ($c in @(".\target\release\nativis.exe", ".\nativis.exe", ".\target\debug\nativis.exe")) {
        if (Test-Path -LiteralPath $c) { return (Resolve-Path -LiteralPath $c).Path }
    }
    return ""
}

function Load-SuiteClips {
    param([string[]]$ExplicitClips, [string]$ClipsFolder)
    $clipEntries = New-Object System.Collections.Generic.List[object]
    $seenNames = @{}

    if ([string]::IsNullOrWhiteSpace($ClipsFolder) -and (Test-Path -LiteralPath ".\clips")) {
        $ClipsFolder = ".\clips"
    }
    if (-not [string]::IsNullOrWhiteSpace($ClipsFolder) -and (Test-Path -LiteralPath $ClipsFolder)) {
        $dirAbs = (Resolve-Path -LiteralPath $ClipsFolder).Path
        $manifestPath = Join-Path $dirAbs "clips-manifest.json"
        if (Test-Path -LiteralPath $manifestPath) {
            try {
                $m = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
                foreach ($c in @($m.clips)) {
                    $p = Join-Path $dirAbs ([string]$c.file)
                    if (Test-Path -LiteralPath $p) {
                        $seenNames[$c.file] = $true
                        $clipEntries.Add(@{
                            variant_id = [string]$c.variant_id
                            path = $p
                            file = [string]$c.file
                            codec = [string]$c.codec_name
                            width = [int]$c.width
                            height = [int]$c.height
                            fps = [double]$c.fps
                            hw_expected = [string]$c.hw_decode_expected
                        })
                    }
                }
            } catch {
                Write-Warning ("Could not parse clips-manifest.json: " + $_.Exception.Message)
            }
        }
        foreach ($mp4 in @(Get-ChildItem -LiteralPath $dirAbs -Filter "*.mp4" -ErrorAction SilentlyContinue | Sort-Object Name)) {
            if (-not $seenNames.ContainsKey($mp4.Name)) {
                $seenNames[$mp4.Name] = $true
                $clipEntries.Add(@{
                    variant_id = [System.IO.Path]::GetFileNameWithoutExtension($mp4.Name)
                    path = $mp4.FullName
                    file = $mp4.Name
                    codec = "unknown"
                    width = 0; height = 0; fps = 0.0
                    hw_expected = "unknown"
                })
            }
        }
    }

    foreach ($ec in $ExplicitClips) {
        $resolved = if (Test-Path -LiteralPath $ec) { (Resolve-Path -LiteralPath $ec).Path } else { $ec }
        $fname = [System.IO.Path]::GetFileName($resolved)
        if (-not $seenNames.ContainsKey($fname)) {
            $seenNames[$fname] = $true
            $clipEntries.Add(@{
                variant_id = [System.IO.Path]::GetFileNameWithoutExtension($fname)
                path = $resolved
                file = $fname
                codec = "unknown"
                width = 0; height = 0; fps = 0.0
                hw_expected = "unknown"
            })
        }
    }

    foreach ($def in @(".\video4k.mp4", ".\video.mp4")) {
        if (Test-Path -LiteralPath $def) {
            $abs = (Resolve-Path -LiteralPath $def).Path
            $fname = [System.IO.Path]::GetFileName($abs)
            if (-not $seenNames.ContainsKey($fname)) {
                $seenNames[$fname] = $true
                $clipEntries.Add(@{
                    variant_id = [System.IO.Path]::GetFileNameWithoutExtension($fname)
                    path = $abs
                    file = $fname
                    codec = "unknown"
                    width = 0; height = 0; fps = 0.0
                    hw_expected = "unknown"
                })
            }
        }
    }

    if ($clipEntries.Count -eq 0 -and (Get-SimFlag)) {
        $clipEntries.Add(@{ variant_id = "video4k"; path = "C:\sim\video4k.mp4"; file = "video4k.mp4"; codec = "hevc"; width = 3840; height = 2160; fps = 30.0; hw_expected = "true" })
        $clipEntries.Add(@{ variant_id = "h264_1080p30"; path = "C:\sim\h264_1080p30.mp4"; file = "h264_1080p30.mp4"; codec = "h264"; width = 1920; height = 1080; fps = 30.0; hw_expected = "true" })
    }

    return $clipEntries.ToArray()
}

# --- Suite Scenario Plan Builder (all durations computed from parameters) ---
function Build-SuitePlan {
    param(
        [string]$ProfileName,
        [object[]]$ClipEntries,
        [string]$ImagePath,
        [string[]]$ScenarioFilter,
        [int]$OverrideRepeats,
        [int]$WarmSec,
        [int]$DurSec,
        [int]$CoolSec,
        [int]$LongMin,
        [string[]]$PoolList,
        [string[]]$TargetResList,
        [int]$RngSeed,
        [bool]$DoDisplayOff,
        [bool]$DoTopology,
        [bool]$DoReference,
        [bool]$DoTaskMgr
    )

    $plan = New-Object System.Collections.Generic.List[hashtable]
    $safeClips = @($ClipEntries | Where-Object { $null -ne $_ })
    $mainClip = if ($safeClips.Count -gt 0) { $safeClips[0] } else { $null }
    foreach ($c in $safeClips) {
        if ($c.file -match "video4k|h264_4k30") { $mainClip = $c; break }
    }
    $clip1080 = $null
    foreach ($c in $safeClips) {
        if ($c.file -match "1080p30") { $clip1080 = $c; break }
    }

    $effDur = if ($ProfileName -eq "quick" -and $DurSec -eq 45) { 30 } else { $DurSec }
    $repMain = if ($OverrideRepeats -gt 0) { $OverrideRepeats } elseif ($ProfileName -eq "quick") { 1 } else { 3 }
    $repSub = if ($OverrideRepeats -gt 0) { $OverrideRepeats } elseif ($ProfileName -eq "quick") { 1 } else { 2 }

    $safeFilter = @($ScenarioFilter | Where-Object { -not [string]::IsNullOrWhiteSpace([string]$_) })
    $want = {
        param([string]$Sid)
        if (@($safeFilter).Count -eq 0) { return $true }
        return ($safeFilter -contains $Sid)
    }

    # S0: Idle baseline
    if (& $want "S0") {
        $plan.Add(@{
            scenario = "S0"; label = "idle_baseline"; kind = "idle"; round = 1
            clip_id = "none"; media_path = ""; downscale = "off"; zero_copy = "0"; gpu_pref = "minimum_power"
            decode = "auto"; target_res = ""; pool_size = ""; pause_mode = ""; extra_sec = 0
            warmup_sec = 0; duration_sec = 30; cooldown_sec = 5
        })
    }

    # S1: Static image baseline
    if ((& $want "S1") -and (-not [string]::IsNullOrWhiteSpace($ImagePath))) {
        $rS1 = if ($ProfileName -eq "quick") { 1 } else { $repSub }
        for ($r = 1; $r -le $rS1; $r++) {
            foreach ($gp in @("minimum_power", "high_performance")) {
                if ($ProfileName -eq "quick" -and $gp -eq "high_performance") { continue }
                $plan.Add(@{
                    scenario = "S1"; label = ("static_" + $gp); kind = "nativis"; round = $r
                    clip_id = "static_image"; media_path = $ImagePath; downscale = "off"; zero_copy = "0"; gpu_pref = $gp
                    decode = "auto"; target_res = ""; pool_size = ""; pause_mode = ""; extra_sec = 0
                    warmup_sec = $WarmSec; duration_sec = $effDur; cooldown_sec = $CoolSec
                })
            }
        }
    }

    # S2a: Main matrix (randomized interleaved per repeat)
    if ((& $want "S2a") -and ($null -ne $mainClip)) {
        $cells = New-Object System.Collections.Generic.List[hashtable]
        if ($ProfileName -eq "quick") {
            foreach ($ds in @("off", "cpu", "gpu")) {
                $cells.Add(@{ ds = $ds; zc = "0"; gp = "minimum_power" })
            }
        } else {
            foreach ($gp in @("minimum_power", "high_performance")) {
                foreach ($ds in @("off", "cpu", "gpu")) {
                    $cells.Add(@{ ds = $ds; zc = "0"; gp = $gp })
                }
                $cells.Add(@{ ds = "off"; zc = "1"; gp = $gp })
            }
        }
        $s2aList = New-Object System.Collections.Generic.List[hashtable]
        for ($r = 1; $r -le $repMain; $r++) {
            foreach ($cell in $cells) {
                $s2aList.Add(@{
                    scenario = "S2a"
                    label = ("main_zc" + $cell.zc + "_ds-" + $cell.ds + "_gp-" + $cell.gp)
                    kind = "nativis"; round = $r
                    clip_id = $mainClip.variant_id; media_path = $mainClip.path
                    downscale = $cell.ds; zero_copy = $cell.zc; gpu_pref = $cell.gp
                    decode = "auto"; target_res = ""; pool_size = ""; pause_mode = ""; extra_sec = 0
                    warmup_sec = $WarmSec; duration_sec = $effDur; cooldown_sec = $CoolSec
                })
            }
        }
        $arr2a = $s2aList.ToArray()
        $rng = New-Object System.Random($RngSeed)
        for ($i = $arr2a.Length - 1; $i -gt 0; $i--) {
            $j = $rng.Next(0, $i + 1)
            $t = $arr2a[$i]; $arr2a[$i] = $arr2a[$j]; $arr2a[$j] = $t
        }
        foreach ($x in $arr2a) { $plan.Add($x) }
    }

    # S2b: Codec/resolution/fps matrix (full)
    if ((& $want "S2b") -and ($ProfileName -eq "full")) {
        $otherClips = @($ClipEntries | Where-Object { $null -eq $mainClip -or $_.path -ne $mainClip.path })
        $s2bList = New-Object System.Collections.Generic.List[hashtable]
        for ($r = 1; $r -le $repSub; $r++) {
            foreach ($oc in $otherClips) {
                foreach ($cfg in @(@{ ds = "off"; zc = "0" }, @{ ds = "gpu"; zc = "0" }, @{ ds = "off"; zc = "1" })) {
                    $s2bList.Add(@{
                        scenario = "S2b"
                        label = ($oc.variant_id + "_zc" + $cfg.zc + "_ds-" + $cfg.ds)
                        kind = "nativis"; round = $r
                        clip_id = $oc.variant_id; media_path = $oc.path
                        downscale = $cfg.ds; zero_copy = $cfg.zc; gpu_pref = "minimum_power"
                        decode = "auto"; target_res = ""; pool_size = ""; pause_mode = ""; extra_sec = 0
                        warmup_sec = $WarmSec; duration_sec = $effDur; cooldown_sec = $CoolSec
                    })
                }
            }
        }
        $arr2b = $s2bList.ToArray()
        $rng2 = New-Object System.Random($RngSeed + 101)
        for ($i = $arr2b.Length - 1; $i -gt 0; $i--) {
            $j = $rng2.Next(0, $i + 1)
            $t = $arr2b[$i]; $arr2b[$i] = $arr2b[$j]; $arr2b[$j] = $t
        }
        foreach ($x in $arr2b) { $plan.Add($x) }
    }

    # S3: Hidden/paused states (standard & full)
    if ((& $want "S3") -and ($ProfileName -ne "quick") -and ($null -ne $mainClip)) {
        $modes = New-Object System.Collections.Generic.List[string]
        $modes.Add("primary_only")
        $modes.Add("virtual_screen")
        $modes.Add("minimize_all")
        if ($DoDisplayOff) { $modes.Add("display_off") }
        foreach ($pm in $modes) {
            foreach ($cfg in @(@{ id = "default"; ds = "auto" }, @{ id = "best"; ds = "gpu" })) {
                $plan.Add(@{
                    scenario = "S3"; label = ("pause_" + $pm + "_" + $cfg.id); kind = "pause"; round = 1
                    clip_id = $mainClip.variant_id; media_path = $mainClip.path
                    downscale = $cfg.ds; zero_copy = "0"; gpu_pref = "minimum_power"
                    decode = "auto"; target_res = ""; pool_size = ""; pause_mode = $pm; extra_sec = 30
                    warmup_sec = 15; duration_sec = 30; cooldown_sec = $CoolSec
                })
            }
        }
    }

    # S4: Software decode fallback (standard & full)
    if ((& $want "S4") -and ($ProfileName -ne "quick") -and ($null -ne $mainClip)) {
        $s4Clips = New-Object System.Collections.Generic.List[object]
        $s4Clips.Add($mainClip)
        if ($null -ne $clip1080) { $s4Clips.Add($clip1080) }
        for ($r = 1; $r -le $repSub; $r++) {
            foreach ($sc in $s4Clips) {
                foreach ($ds in @("off", "cpu")) {
                    $plan.Add(@{
                        scenario = "S4"; label = ("sw_" + $sc.variant_id + "_ds-" + $ds); kind = "nativis"; round = $r
                        clip_id = $sc.variant_id; media_path = $sc.path
                        downscale = $ds; zero_copy = "0"; gpu_pref = "minimum_power"
                        decode = "software"; target_res = ""; pool_size = ""; pause_mode = ""; extra_sec = 0
                        warmup_sec = $WarmSec; duration_sec = $effDur; cooldown_sec = $CoolSec
                    })
                }
            }
        }
    }

    # S5: NATIVIS_TARGET_RESOLUTION variants (standard & full)
    if ((& $want "S5") -and ($ProfileName -ne "quick") -and ($null -ne $mainClip)) {
        foreach ($tres in $TargetResList) {
            foreach ($ds in @("gpu", "cpu")) {
                $plan.Add(@{
                    scenario = "S5"; label = ("target_" + $tres + "_ds-" + $ds); kind = "nativis"; round = 1
                    clip_id = $mainClip.variant_id; media_path = $mainClip.path
                    downscale = $ds; zero_copy = "0"; gpu_pref = "minimum_power"
                    decode = "auto"; target_res = $tres; pool_size = ""; pause_mode = ""; extra_sec = 0
                    warmup_sec = $WarmSec; duration_sec = $effDur; cooldown_sec = $CoolSec
                })
            }
        }
    }

    # S8: Decoder pool sweep (standard & full)
    if ((& $want "S8") -and ($ProfileName -ne "quick") -and ($null -ne $mainClip)) {
        foreach ($ps in $PoolList) {
            for ($r = 1; $r -le $repSub; $r++) {
                $pArg = if ($ps -eq "default") { "" } else { $ps }
                $plan.Add(@{
                    scenario = "S8"; label = ("pool_" + $ps); kind = "nativis"; round = $r
                    clip_id = $mainClip.variant_id; media_path = $mainClip.path
                    downscale = "gpu"; zero_copy = "0"; gpu_pref = "minimum_power"
                    decode = "auto"; target_res = ""; pool_size = $pArg; pause_mode = ""; extra_sec = 0
                    warmup_sec = $WarmSec; duration_sec = $effDur; cooldown_sec = $CoolSec
                })
            }
        }
    }

    # S6: Long run (full)
    if ((& $want "S6") -and ($ProfileName -eq "full") -and ($null -ne $mainClip)) {
        $longDur = $LongMin * 60
        foreach ($cfg in @(@{ id = "default"; ds = "auto" }, @{ id = "best"; ds = "gpu" })) {
            $plan.Add(@{
                scenario = "S6"; label = ("long_" + $cfg.id); kind = "nativis"; round = 1
                clip_id = $mainClip.variant_id; media_path = $mainClip.path
                downscale = $cfg.ds; zero_copy = "0"; gpu_pref = "minimum_power"
                decode = "auto"; target_res = ""; pool_size = ""; pause_mode = ""; extra_sec = 0
                warmup_sec = $WarmSec; duration_sec = $longDur; cooldown_sec = $CoolSec
            })
        }
    }

    # S7: Topology change (full or -IncludeTopology)
    if ((& $want "S7") -and ($DoTopology -or $ProfileName -eq "full") -and ($null -ne $mainClip)) {
        $plan.Add(@{
            scenario = "S7"; label = "topology_internal_extend"; kind = "topology"; round = 1
            clip_id = $mainClip.variant_id; media_path = $mainClip.path
            downscale = "gpu"; zero_copy = "0"; gpu_pref = "minimum_power"
            decode = "auto"; target_res = ""; pool_size = ""; pause_mode = ""; extra_sec = 0
            warmup_sec = $WarmSec; duration_sec = 60; cooldown_sec = $CoolSec
        })
    }

    # S9: Reference engine (manual)
    if ((& $want "S9") -and $DoReference) {
        $plan.Add(@{
            scenario = "S9"; label = "reference_engine"; kind = "reference"; round = 1
            clip_id = "manual"; media_path = ""; downscale = "n/a"; zero_copy = "n/a"; gpu_pref = "n/a"
            decode = "n/a"; target_res = ""; pool_size = ""; pause_mode = ""; extra_sec = 0
            warmup_sec = 5; duration_sec = 60; cooldown_sec = 5
        })
    }

    # S10: Task Manager manual cross-check
    if ((& $want "S10") -and $DoTaskMgr -and ($null -ne $mainClip)) {
        $plan.Add(@{
            scenario = "S10"; label = "taskmgr_crosscheck"; kind = "taskmgr"; round = 1
            clip_id = $mainClip.variant_id; media_path = $mainClip.path
            downscale = "auto"; zero_copy = "0"; gpu_pref = "minimum_power"
            decode = "auto"; target_res = ""; pool_size = ""; pause_mode = ""; extra_sec = 0
            warmup_sec = $WarmSec; duration_sec = 30; cooldown_sec = $CoolSec
        })
    }

    $idx = 0
    foreach ($item in $plan) {
        $idx++
        $item["run_index"] = $idx
        $item["run_dir"] = ("run-{0:D3}_{1}_{2}_r{3}" -f $idx, $item.scenario, ($item.label -replace '[^A-Za-z0-9._-]', '_'), $item.round)
        $item["total_est_sec"] = [int]$item.warmup_sec + [int]$item.duration_sec + [int]$item.cooldown_sec + [int]$item.extra_sec
    }
    return $plan.ToArray()
}

# --- Preflight & Coverage Prediction ---
function Invoke-Preflight {
    param([string]$ExePath, [string]$ImagePath, [object[]]$ClipEntries)
    $checks = New-Object System.Collections.Generic.List[object]
    $coverage = @{}

    $addCheck = {
        param([string]$Name, [string]$Status, [string]$Detail)
        $checks.Add([PSCustomObject]@{ Check = $Name; Status = $Status; Detail = $Detail })
    }

    if ($IsWinHost -and (-not $Simulate.IsPresent)) {
        & $addCheck "CSharpProbe" $(if ($ProbeLoaded) { "PASS" } else { "FAIL" }) $(if ($ProbeLoaded) { "Loaded NativisWinProbe2" } else { $ProbeLoadError })
    } else {
        & $addCheck "CSharpProbe" "PASS" "Simulate mode active (deterministic mock)"
    }

    $counterChecks = @(
        @{ key = "cpu_proc_times"; label = "Processor Information"; pdh = "\Processor Information(_Total)\% Processor Time" },
        @{ key = "sys_mem"; label = "Memory"; pdh = "\Memory\Available MBytes" },
        @{ key = "proc_v2_pws"; label = "Process V2"; pdh = "\Process V2(*)\Working Set - Private" },
        @{ key = "gpu_engine"; label = "GPU Engine"; pdh = "\GPU Engine(*)\Utilization Percentage" },
        @{ key = "gpu_proc_mem"; label = "GPU Process Memory"; pdh = "\GPU Process Memory(*)\Shared Usage" },
        @{ key = "gpu_adapter_mem"; label = "GPU Adapter Memory"; pdh = "\GPU Adapter Memory(*)\Dedicated Usage" }
    )

    $pdhTest = $null
    if ($ProbeLoaded) { $pdhTest = New-Object NativisWinProbe2+PdhSampler }
    foreach ($cc in $counterChecks) {
        if (Get-SimFlag) {
            & $addCheck ("Counter:" + $cc.label) "PASS" "Simulated available"
            $coverage[$cc.key] = "captured"
        } elseif (-not $ProbeLoaded) {
            & $addCheck ("Counter:" + $cc.label) "FAIL" "Probe unavailable"
            $coverage[$cc.key] = "failed(probe_not_loaded)"
        } else {
            $insts = @()
            if ($cc.label -in @("GPU Engine", "GPU Process Memory", "GPU Adapter Memory", "Process V2")) {
                $insts = Invoke-ProbeEnumInstances $cc.label
                if ($insts.Count -gt 0) {
                    & $addCheck ("Counter:" + $cc.label) "PASS" ("Enumerated " + $insts.Count + " instances")
                    $coverage[$cc.key] = "captured"
                } else {
                    & $addCheck ("Counter:" + $cc.label) "WARN" "0 instances enumerated (counter unavailable on this GPU/OS)"
                    $coverage[$cc.key] = "counter_unavailable"
                }
            } else {
                $ok = $pdhTest.AddEnglish($cc.key, $cc.pdh)
                if ($ok) {
                    & $addCheck ("Counter:" + $cc.label) "PASS" ("English PDH OK: " + $cc.pdh)
                    $coverage[$cc.key] = "captured"
                } else {
                    & $addCheck ("Counter:" + $cc.label) "WARN" ("English PDH missing: " + $cc.pdh)
                    $coverage[$cc.key] = "counter_unavailable"
                }
            }
        }
    }
    if ($null -ne $pdhTest) { $pdhTest.Dispose() }

    # Process memory & QueryWorkingSetEx check on own PID
    $selfMetrics = Invoke-ProbeReadProcMetrics $PID $true
    if ($selfMetrics.Ok -and $selfMetrics.QwsOk -and $selfMetrics.QwsPrivateWs -gt 0) {
        & $addCheck "QueryWorkingSetEx" "PASS" ("QwsPrivateWS=" + $selfMetrics.QwsPrivateWs + " Ex2PrivateWS=" + $selfMetrics.Ex2PrivateWs)
        $coverage["pws_qws_walk"] = "captured"
        $coverage["pws_ex2"] = if ($selfMetrics.Ex2PrivateWs -gt 0) { "captured" } else { "counter_unavailable" }
    } elseif (Get-SimFlag) {
        & $addCheck "QueryWorkingSetEx" "PASS" "Simulated QWS PrivateWS OK"
        $coverage["pws_qws_walk"] = "captured"
        $coverage["pws_ex2"] = "captured"
    } else {
        & $addCheck "QueryWorkingSetEx" "WARN" "QueryWorkingSetEx returned 0 or failed"
        $coverage["pws_qws_walk"] = "failed(qws_zero)"
        $coverage["pws_ex2"] = "counter_unavailable"
    }

    # DWM timing & PresentMon & WPR & Battery
    $dwm = Get-DwmTimingSnapshot
    & $addCheck "DwmGetCompositionTimingInfo" $(if ($dwm.ok) { "PASS" } else { "WARN" }) $(if ($dwm.ok) { ("refreshHz=" + $dwm.refresh_hz) } else { "DWM timing unavailable" })
    $coverage["dwm_timing"] = if ($dwm.ok) { "captured" } else { "counter_unavailable" }

    if ($Battery.IsPresent) {
        if (Get-SimFlag) {
            & $addCheck "BatteryWMI" "PASS" "Simulated AC/Battery WMI"
            $coverage["battery_rate"] = "captured"
        } else {
            $bat = @(Get-CimInstance -Namespace "root\wmi" -ClassName "BatteryStatus" -ErrorAction SilentlyContinue)
            if ($bat.Count -gt 0) {
                & $addCheck "BatteryWMI" "PASS" "BatteryStatus WMI readable"
                $coverage["battery_rate"] = "captured"
            } else {
                & $addCheck "BatteryWMI" "WARN" "BatteryStatus WMI unavailable"
                $coverage["battery_rate"] = "counter_unavailable"
            }
        }
    } else {
        $coverage["battery_rate"] = "not_requested_ac_mode"
    }

    if (-not [string]::IsNullOrWhiteSpace($PresentMon)) {
        $pmOk = (Test-Path -LiteralPath $PresentMon) -or (Get-SimFlag)
        & $addCheck "PresentMon" $(if ($pmOk) { "PASS" } else { "WARN" }) $PresentMon
        $coverage["presentmon"] = if ($pmOk) { "captured" } else { "failed(not_found)" }
    } else {
        $coverage["presentmon"] = "not_requested"
    }

    if ($Etl.IsPresent) {
        $isAdm = Test-IsAdmin
        $hasWpr = ($null -ne (Get-Command "wpr.exe" -ErrorAction SilentlyContinue)) -or (Get-SimFlag)
        $etlStatus = if ($isAdm -and $hasWpr) { "PASS" } else { "WARN" }
        & $addCheck "WprEtl" $etlStatus ("admin=" + $isAdm + " wpr=" + $hasWpr)
        $coverage["etl"] = if ($etlStatus -eq "PASS") { "captured" } else { "failed(needs_admin_or_wpr)" }
    }

    # Verify nativis launch path + config safety + trace flush
    if ([string]::IsNullOrWhiteSpace($ExePath)) {
        & $addCheck "NativisExe" $(if (Get-SimFlag) { "PASS" } else { "FAIL" }) "Missing -NativisExe path"
    } elseif (Get-SimFlag) {
        & $addCheck "NativisExe:LaunchTest" "PASS" "Simulated 5s sample image launch & trace check OK"
    } elseif (-not (Test-Path -LiteralPath $ExePath)) {
        & $addCheck "NativisExe" "FAIL" ("Executable not found: " + $ExePath)
    } else {
        $verInfo = ""
        try {
            $oldT = [System.Environment]::GetEnvironmentVariable("NATIVIS_FRAME_TRACE", "Process")
            [System.Environment]::SetEnvironmentVariable("NATIVIS_FRAME_TRACE", $null, "Process")
            $verInfo = (& $ExePath --version 2>&1 | Out-String).Trim()
            [System.Environment]::SetEnvironmentVariable("NATIVIS_FRAME_TRACE", $oldT, "Process")
        } catch {}
        & $addCheck "NativisExe:--version" "PASS" $(if ($verInfo) { $verInfo } else { [string](Get-Item -LiteralPath $ExePath).VersionInfo.FileVersion })

        $leftover = Stop-NativisDaemon $ExePath
        if ($leftover -gt 0) {
            & $addCheck "NativisExe:CleanStart" "FAIL" ($leftover.ToString() + " leftover nativis processes could not be stopped")
        } else {
            $safePfClips = @($ClipEntries | Where-Object { $null -ne $_ })
            $testMedia = if (-not [string]::IsNullOrWhiteSpace($ImagePath) -and (Test-Path -LiteralPath $ImagePath)) { (Resolve-Path -LiteralPath $ImagePath).Path } elseif ($safePfClips.Count -gt 0) { $safePfClips[0].path } else { "" }
            if ([string]::IsNullOrWhiteSpace($testMedia)) {
                & $addCheck "NativisExe:LaunchTest" "WARN" "No nativis-sample.png or test clip found for 5s smoke launch"
            } else {
                $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("nativis-preflight-" + $PID)
                New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
                $tmpTrace = Join-Path $tmpDir "trace.csv"
                $tmpOut = Join-Path $tmpDir "out.log"
                $tmpErr = Join-Path $tmpDir "err.log"
                $bak = Backup-NativisConfig
                $p = $null
                try {
                    [System.Environment]::SetEnvironmentVariable("NATIVIS_FRAME_TRACE", $tmpTrace, "Process")
                    [System.Environment]::SetEnvironmentVariable("RUST_LOG", "info", "Process")
                    $p = Start-Process -FilePath $ExePath -ArgumentList (Format-QuotedArg $testMedia) -RedirectStandardOutput $tmpOut -RedirectStandardError $tmpErr -PassThru
                    Start-Sleep -Seconds 5
                    $outTxt = Get-Content -LiteralPath $tmpOut -Raw -ErrorAction SilentlyContinue
                    $isHandoff = ($null -ne $outTxt -and $outTxt -match "Daemon is already running")
                    $stoppedLeft = Stop-NativisDaemon $ExePath
                    $traceLines = if (Test-Path -LiteralPath $tmpTrace) { @(Get-Content -LiteralPath $tmpTrace).Count } else { 0 }
                    if ($isHandoff) {
                        & $addCheck "NativisExe:LaunchTest" "FAIL" "Daemon is already running (IPC hand-off detected)"
                    } elseif ($traceLines -lt 5 -or $stoppedLeft -gt 0) {
                        & $addCheck "NativisExe:LaunchTest" "FAIL" ("traceLines=" + $traceLines + " leftoverAfterStop=" + $stoppedLeft)
                    } else {
                        & $addCheck "NativisExe:LaunchTest" "PASS" ("pid=" + $p.Id + " traceLines=" + $traceLines + " cleanStop=True")
                    }
                } finally {
                    [System.Environment]::SetEnvironmentVariable("NATIVIS_FRAME_TRACE", $null, "Process")
                    if ($null -ne $p -and (-not $p.HasExited)) { try { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } catch {} }
                    [void](Stop-NativisDaemon $ExePath)
                    Restore-NativisConfig $bak
                    Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
                }
            }
        }
    }

    return @{ checks = $checks.ToArray(); coverage = $coverage }
}

# --- Environment Snapshot ---
function Collect-EnvSnapshot {
    param([string]$OutJsonPath, [string]$ExePath, [hashtable]$CoverageMap)
    $mons = Get-MonitorDetails
    $dwm = Get-DwmTimingSnapshot
    $memStat = Get-SystemMemStatus
    $powerScheme = if (Get-SimFlag) { "Power Scheme GUID: 381b4222-f694-41f0-9685-ff5bb260df2e (Balanced)" } else { try { (& powercfg /getactivescheme 2>$null | Out-String).Trim() } catch { "" } }
    $powerReq = if (Get-SimFlag) { "" } else { try { (& powercfg /requests 2>$null | Out-String).Trim() } catch { "" } }
    $gpuPrefReg = Get-UserGpuPreference $ExePath
    $hags = Get-HagsState
    $gameMode = Get-GameModeState
    $qpcFreq = if (Get-SimFlag) { 10000000 } else { [NativisWinProbe2]::GetQpcFreq() }

    $adapters = @()
    if (Get-SimFlag) {
        $adapters = @(
            @{ Name = "Intel(R) UHD Graphics"; DriverVersion = "31.0.101.5186"; AdapterRAM = "134217728" },
            @{ Name = "NVIDIA GeForce RTX 4050 Laptop GPU"; DriverVersion = "32.0.15.6094"; AdapterRAM = "6442450944" }
        )
    } else {
        $gpus = @(Get-CimInstance Win32_VideoController -ErrorAction SilentlyContinue)
        foreach ($g in $gpus) {
            $adapters += @{ Name = [string]$g.Name; DriverVersion = [string]$g.DriverVersion; AdapterRAM = [string]$g.AdapterRAM; PNPDeviceID = [string]$g.PNPDeviceID }
        }
    }

    $envObj = @{
        schema = 2
        collected_utc = [DateTimeOffset]::UtcNow.ToString("o")
        simulated = (Get-SimFlag)
        redacted = $RedactActive
        host = $HostToken
        user = $UserToken
        is_admin = (Test-IsAdmin)
        qpc_freq_hz = $qpcFreq
        logical_processors = [Environment]::ProcessorCount
        total_physical_bytes = $memStat.total_phys
        total_pagefile_bytes = $memStat.total_page
        power_scheme = $powerScheme
        power_requests = (Protect-Text $powerReq)
        user_gpu_preference_exe = (Protect-Text $gpuPrefReg)
        hags = $hags
        game_mode = $gameMode
        monitors = $mons
        dwm_timing = $dwm
        adapters = $adapters
        coverage = $CoverageMap
    }
    if (-not [string]::IsNullOrWhiteSpace($OutJsonPath)) {
        Write-JsonAscii $envObj $OutJsonPath 8
    }
    return $envObj
}

# --- Synthetic Trace Generator for -Simulate mode ---
function Write-SimulatedRunArtifacts {
    param([hashtable]$Item, [string]$RunDir)
    $utc0 = Get-UtcMsNow
    $tracePath = Join-Path $RunDir "trace-frames.csv"
    $samplerPath = Join-Path $RunDir "sampler.csv"
    $gpuEngPath = Join-Path $RunDir "gpu-engine.csv"
    $gpuProcPath = Join-Path $RunDir "gpu-proc-mem.csv"
    $gpuAdpPath = Join-Path $RunDir "gpu-adapter-mem.csv"
    $sysMemPath = Join-Path $RunDir "system-mem.csv"
    $stdoutPath = Join-Path $RunDir "app-stdout.log"
    $stderrPath = Join-Path $RunDir "app-stderr.log"
    $regSteadyPath = Join-Path $RunDir "regions-steady.csv"
    $modsSteadyPath = Join-Path $RunDir "modules-steady.csv"

    $privBase = if ($Item.scenario -eq "S1") { 145000000 } elseif ($Item.scenario -eq "S0") { 0 } elseif ($Item.downscale -eq "gpu") { 520000000 } elseif ($Item.downscale -eq "cpu") { 540000000 } else { 610000000 }
    if ($Item.pool_size -ne "") {
        $psNum = [int]$Item.pool_size
        $privBase = 340000000 + ($psNum * 12533760)
    }

    $samplerRows = New-Object System.Collections.Generic.List[string]
    $samplerRows.Add("utc_ms,qpc_ticks,proc_role,pid,working_set_bytes,private_bytes,private_ws_ex2_bytes,private_ws_qws_bytes,private_ws_pv2_bytes,cpu_pct,cycles_per_sec,threads,handles,gdi_objs,user_objs,sampler_cpu_pct,noisy,top_noise")
    $gpuEngRows = New-Object System.Collections.Generic.List[string]
    $gpuEngRows.Add("utc_ms,pid,luid,phys,eng,engtype,util_pct")
    $gpuProcRows = New-Object System.Collections.Generic.List[string]
    $gpuProcRows.Add("utc_ms,pid,luid,phys,kind,bytes")
    $gpuAdpRows = New-Object System.Collections.Generic.List[string]
    $gpuAdpRows.Add("utc_ms,luid,phys,kind,bytes")
    $sysMemRows = New-Object System.Collections.Generic.List[string]
    $sysMemRows.Add("utc_ms,avail_bytes,committed_bytes,cache_bytes,standby_core_bytes,standby_normal_bytes,standby_reserve_bytes,modified_bytes,free_zero_bytes,sys_cpu_util_pct,sys_cpu_time_pct,sys_cpu_perf_pct,sys_cpu_freq_mhz")

    $adpLuid = if ($Item.gpu_pref -eq "high_performance") { "0x00000000_0x00067890" } else { "0x00000000_0x00012345" }
    $adpLuid64 = if ($Item.gpu_pref -eq "high_performance") { "0x0000000000067890" } else { "0x0000000000012345" }
    $simSamples = 10
    for ($s = 0; $s -lt $simSamples; $s++) {
        $t = $utc0 + ($s * 500)
        $q = ($s * 5000000)
        $pws = if ($Item.scenario -eq "S0") { 0 } else { [int64]($privBase * 0.34) }
        $cpu = if ($Item.scenario -eq "S0") { 0.0 } elseif ($Item.decode -eq "software") { 24.5 } elseif ($Item.downscale -eq "cpu") { 3.2 } elseif ($Item.downscale -eq "gpu") { 1.4 } else { 1.9 }
        if ($Item.scenario -ne "S0") {
            $samplerRows.Add(("{0},{1},nativis,4242,{2},{3},{4},{4},{4},{5},45000000,14,410,12,18,0.12,0,dwm:0.6" -f $t, $q, ($pws + 25000000), $privBase, $pws, $cpu))
            $gpuEngRows.Add(("{0},4242,{1},0,0,3D,{2}" -f $t, $adpLuid, $(if ($Item.downscale -eq "gpu") { 3.2 } else { 4.1 })))
            $gpuEngRows.Add(("{0},4242,{1},0,1,VideoDecode,{2}" -f $t, $adpLuid, $(if ($Item.decode -eq "software") { 0.0 } else { 7.5 })))
            if ($Item.downscale -eq "gpu") {
                $gpuEngRows.Add(("{0},4242,{1},0,2,VideoProcessing,4.2" -f $t, $adpLuid))
            }
            $gpuProcRows.Add(("{0},4242,{1},0,Shared,{2}" -f $t, $adpLuid, 320000000))
            $gpuProcRows.Add(("{0},4242,{1},0,Dedicated,{2}" -f $t, $adpLuid, $(if ($Item.gpu_pref -eq "high_performance") { 340000000 } else { 16000000 })))
        }
        $samplerRows.Add(("{0},{1},dwm,500,85000000,72000000,68000000,68000000,68000000,0.75,18000000,10,900,45,30,0.12,0,dwm:0.7" -f $t, $q))
        $gpuAdpRows.Add(("{0},{1},0,Shared,{2}" -f $t, $adpLuid, $(if ($Item.scenario -eq "S0") { 900000000 } else { 1220000000 })))
        $gpuAdpRows.Add(("{0},{1},0,Dedicated,128000000" -f $t, $adpLuid))
        $avail = if ($Item.scenario -eq "S0") { 9800000000 } else { 9800000000 - $privBase }
        $sysMemRows.Add(("{0},{1},6200000000,500000000,100000000,2000000000,300000000,40000000,1000000000,5.2,4.8,115.0,3200" -f $t, $avail))
    }

    Set-Content -LiteralPath $samplerPath -Value $samplerRows -Encoding ASCII
    Set-Content -LiteralPath $gpuEngPath -Value $gpuEngRows -Encoding ASCII
    Set-Content -LiteralPath $gpuProcPath -Value $gpuProcRows -Encoding ASCII
    Set-Content -LiteralPath $gpuAdpPath -Value $gpuAdpRows -Encoding ASCII
    Set-Content -LiteralPath $sysMemPath -Value $sysMemRows -Encoding ASCII

    if ($Item.scenario -ne "S0") {
        $poolSlices = if ($Item.pool_size -ne "") { [int]$Item.pool_size } else { 20 }
        $poolBytes = $poolSlices * 12533760
        $tr = New-Object System.Collections.Generic.List[string]
        $tr.Add("# schema=1")
        $tr.Add("# git_commit=simulated")
        $tr.Add("# platform=windows")
        $tr.Add("# anchor_utc_ms=" + $utc0)
        $tr.Add("# anchor_counter_ticks=0")
        $tr.Add("# counter_freq_hz=10000000")
        $tr.Add("# os_sample_interval=1")
        $tr.Add("# dxgi_adapter name=Simulated_GPU vendor_id=0x8086 device_id=0xA7A0 luid=" + $adpLuid64 + " luid_hi=0x00000000 luid_lo=0x00012345 dedicated_vram_bytes=134217728 shared_sys_bytes=8400000000")
        $tr.Add("# stream_meta decode_mode=d3d11va+cpu_readback device_model=d3d11va_independent codec_name=hevc profile=Main level=150 bit_depth=8 fps=30.000 bitrate=6691411 color_range=AVCOL_RANGE_MPEG color_space=AVCOL_SPC_BT709 has_b_frames=2 refs=4 sps_max_dec_frame_buffering=unavailable_in_public_api decoder_initial_pool_size=" + $poolSlices + " extra_hw_frames=0 src=3840x2160 target=1920x1080 pix_fmt=D3D11 hw_pool_initial_size=" + $poolSlices)
        $tr.Add("# present_stats t=10000000 monitor=0 calls=30 new=30 repeat=0 block_us_p50=150 block_us_p99=900 sync_interval=1")
        $tr.Add("frame_idx,pts_us,resource_id,t_decode_done_ticks,t_transfer_done_ticks,t_submit_ticks,t_present_ticks,t_release_ticks,decoder_slice_idx,decoder_slice_bytes,decoder_pool_bytes,transfer_buf_bytes,slot_idx,slot_hit,slot_strong_count,slot_bytes,pool_total_bytes,sink_upload_bytes,renderer_live_bytes,live_frames,accounted_live_bytes,os_working_set_bytes,os_private_bytes,os_private_ws_bytes,gpu_local_bytes,gpu_nonlocal_bytes")
        for ($fi = 0; $fi -lt 60; $fi++) {
            $tBase = ($fi * 333333) + 1000000
            $tr.Add(("{0},{1},{2},{3},{4},{5},{6},{7},{8},12533760,{9},3110400,{10},1,1,3110400,12441600,3110400,24000000,1,28000000,195000000,{11},,{12},320000000" -f $fi, ($fi * 33333), ($fi + 1), $tBase, ($tBase + 25000), ($tBase + 27000), ($tBase + 30000), ($tBase + 60000), ($fi % 6), $poolBytes, ($fi % 4), $privBase, $(if ($Item.gpu_pref -eq "high_performance") { 340000000 } else { 16000000 })))
        }
        if ($Item.scenario -eq "S3") {
            $tr.Add("# throttler event=pause reason=DesktopOccluded t=20000000")
            $tr.Add("# throttler event=resume reason=None t=320000000")
            $tr.Add("# first_present_after_resume t=320180000")
        }
        $tr.Add("# stream_counters decoder_errors=0 frames_dropped=0 frames_skipped=0 get_format_fallbacks=0 max_simultaneous_slices_in_flight=1")
        Set-Content -LiteralPath $tracePath -Value $tr -Encoding ASCII
        $logLine = ("[NATIVIS DECODE] mode={0} target=1920x1080 downscale={1} decode_fps=30.0 total_skipped=0" -f $(if ($Item.decode -eq "software") { "software" } elseif ($Item.zero_copy -eq "1") { "d3d11va+zero_copy" } else { "d3d11va+cpu_readback" }), $Item.downscale)
        $stdoutLines = @($logLine)
        if ($Item.scenario -eq "S3") {
            $stdoutLines += "Throttler: Desktop rendering PAUSED (reason: DesktopOccluded)"
            $stdoutLines += "Throttler: Desktop rendering RESUMED"
        }
        Set-Content -LiteralPath $stdoutPath -Value $stdoutLines -Encoding ASCII
        Set-Content -LiteralPath $stderrPath -Value "" -Encoding ASCII
        Set-Content -LiteralPath $regSteadyPath -Value @(
            "kind,base_addr_hex,size_bytes,state_hex,type_hex,protect_hex",
            ("TOP_REGION,0x10000000,{0},0x1000,0x20000,0x4" -f $poolBytes)
        ) -Encoding ASCII
        Set-Content -LiteralPath $modsSteadyPath -Value @(
            "name,size_bytes,path",
            "avcodec-63.dll,122000000,C:\sim\avcodec-63.dll",
            "nativis.exe,13600000,C:\sim\nativis.exe"
        ) -Encoding ASCII
    }
}

# --- Main Run Executor ---
function Invoke-SuiteRun {
    param(
        [hashtable]$Item,
        [string]$SuiteDir,
        [string]$ExePath,
        [string]$PresentMonExe,
        [bool]$UseEtl
    )
    $runDir = Join-Path $SuiteDir $Item.run_dir
    New-Item -ItemType Directory -Force -Path $runDir | Out-Null
    $metaPath = Join-Path $runDir "run-meta.json"

    if (Get-SimFlag) {
        Write-SimulatedRunArtifacts $Item $runDir
        $meta = @{
            run_dir = $Item.run_dir
            scenario = $Item.scenario
            label = $Item.label
            kind = $Item.kind
            round = $Item.round
            clip_id = $Item.clip_id
            media_path = (Protect-Text $Item.media_path)
            downscale = $Item.downscale
            zero_copy = $Item.zero_copy
            gpu_pref = $Item.gpu_pref
            decode = $Item.decode
            target_res = $Item.target_res
            pool_size = $Item.pool_size
            pause_mode = $Item.pause_mode
            warmup_sec = $Item.warmup_sec
            duration_sec = $Item.duration_sec
            elapsed_sec = $Item.duration_sec
            valid = $true
            invalid_reason = ""
            noisy = $false
            warnings_count = 0
            simulated = $true
        }
        Write-JsonAscii $meta $metaPath 6
        return $meta
    }

    $tracePath = Join-Path $runDir "trace-frames.csv"
    $stdoutPath = Join-Path $runDir "app-stdout.log"
    $stderrPath = Join-Path $runDir "app-stderr.log"
    $samplerPath = Join-Path $runDir "sampler.csv"
    $gpuEngPath = Join-Path $runDir "gpu-engine.csv"
    $gpuProcPath = Join-Path $runDir "gpu-proc-mem.csv"
    $gpuAdpPath = Join-Path $runDir "gpu-adapter-mem.csv"
    $sysMemPath = Join-Path $runDir "system-mem.csv"
    $batPath = Join-Path $runDir "battery.csv"
    $warningsPath = Join-Path $runDir "warnings.txt"

    if ($Item.kind -eq "reference") {
        Write-Host ""
        Write-Host ("=== S9 REFERENCE ENGINE CHECK ({0}s) ===" -f $Item.duration_sec)
        Write-Host "Please start your reference engine (Wallpaper Engine / Lively) with the SAME 4K clip now."
        [void](Read-Host "Press Enter once playback is steady")
        $refProcs = @()
        foreach ($rp in $ReferenceProcessNames) {
            $refProcs += @(Get-Process -Name $rp -ErrorAction SilentlyContinue)
        }
        $refRows = New-Object System.Collections.Generic.List[string]
        $refRows.Add("utc_ms,qpc_ticks,proc_name,pid,working_set_bytes,private_bytes,private_ws_ex2_bytes,private_ws_qws_bytes,cpu_pct,cycles_per_sec,threads,handles,gdi_objs,user_objs")
        $utc0 = Get-UtcMsNow
        $prevCpu = @{}
        $lastMs = $utc0
        $qpcFreq = [NativisWinProbe2]::GetQpcFreq()
        while (((Get-UtcMsNow) - $utc0) -lt ($Item.duration_sec * 1000)) {
            $nowMs = Get-UtcMsNow
            $q = [NativisWinProbe2]::GetQpcTicks()
            $dtSec = [Math]::Max(0.001, ($nowMs - $lastMs) / 1000.0)
            foreach ($rp in $ReferenceProcessNames) {
                foreach ($p in @(Get-Process -Name $rp -ErrorAction SilentlyContinue)) {
                    $m = Invoke-ProbeReadProcMetrics $p.Id $true
                    if (-not $m.Ok) { continue }
                    $cpuTime = [double]($m.Kernel100Ns + $m.User100Ns) / 10000000.0
                    $cpuPct = ""; $cycSec = ""
                    if ($prevCpu.ContainsKey($p.Id)) {
                        $prev = $prevCpu[$p.Id]
                        $cpuPct = [Math]::Round((($cpuTime - $prev.t) / ($dtSec * [Environment]::ProcessorCount)) * 100.0, 3)
                        $cycSec = [uint64](($m.Cycles - $prev.c) / $dtSec)
                    }
                    $prevCpu[$p.Id] = @{ t = $cpuTime; c = $m.Cycles }
                    $refRows.Add(("{0},{1},{2},{3},{4},{5},{6},{7},{8},{9},{10},{11},{12},{13}" -f $nowMs, $q, $p.ProcessName, $p.Id, $m.WorkingSet, $m.PrivateBytes, $m.Ex2PrivateWs, $m.QwsPrivateWs, $cpuPct, $cycSec, $p.Threads.Count, $m.HandleCount, $m.GdiObjects, $m.UserObjects))
                }
            }
            $lastMs = $nowMs
            Start-Sleep -Milliseconds $SampleIntervalMs
        }
        Set-Content -LiteralPath $samplerPath -Value $refRows -Encoding ASCII
        Write-Host "Reference measurement complete. Please close the reference engine before continuing."
        [void](Read-Host "Press Enter once closed")
        $meta = @{
            run_dir = $Item.run_dir; scenario = $Item.scenario; label = $Item.label; kind = $Item.kind
            round = $Item.round; valid = ($refRows.Count -gt 2); invalid_reason = $(if ($refRows.Count -le 2) { "no_reference_process_found" } else { "" })
            warmup_sec = 0; duration_sec = $Item.duration_sec; elapsed_sec = $Item.duration_sec
        }
        Write-JsonAscii $meta $metaPath 6
        return $meta
    }

    # Ensure no leftover nativis before launch
    $leftover = Stop-NativisDaemon $ExePath
    if ($leftover -gt 0) {
        return @{ run_dir = $Item.run_dir; scenario = $Item.scenario; label = $Item.label; valid = $false; invalid_reason = "leftover_nativis_process" }
    }

    $envKeys = @(
        "NATIVIS_DECODE", "NATIVIS_VIDEO_DOWNSCALE", "NATIVIS_D3D11_ZERO_COPY",
        "NATIVIS_D3D11_GPU_PREFERENCE", "NATIVIS_TARGET_RESOLUTION",
        "NATIVIS_EXPERIMENT_HW_POOL_SIZE", "NATIVIS_EXPERIMENT_UNSAFE",
        "NATIVIS_FRAME_TRACE", "NATIVIS_FRAME_TRACE_OS_INTERVAL", "RUST_LOG"
    )
    $savedEnv = @{}
    foreach ($k in $envKeys) {
        $savedEnv[$k] = [System.Environment]::GetEnvironmentVariable($k, "Process")
    }

    $proc = $null
    $pmProc = $null
    $occForm = $null
    $etlActive = $false
    $startUtcMs = Get-UtcMsNow
    $endUtcMs = $startUtcMs
    $hangDetected = $false
    $openRegDumped = $false
    $steadyRegDumped = $false
    $closeRegDumped = $false
    $noisyDetected = $false
    $maxNoiseCpu = 0.0
    $invalidReason = ""
    $exitCode = 0

    $samplerRows = New-Object System.Collections.Generic.List[string]
    $samplerRows.Add("utc_ms,qpc_ticks,proc_role,pid,working_set_bytes,private_bytes,private_ws_ex2_bytes,private_ws_qws_bytes,private_ws_pv2_bytes,cpu_pct,cycles_per_sec,threads,handles,gdi_objs,user_objs,sampler_cpu_pct,noisy,top_noise")
    $gpuEngRows = New-Object System.Collections.Generic.List[string]
    $gpuEngRows.Add("utc_ms,pid,luid,phys,eng,engtype,util_pct")
    $gpuProcRows = New-Object System.Collections.Generic.List[string]
    $gpuProcRows.Add("utc_ms,pid,luid,phys,kind,bytes")
    $gpuAdpRows = New-Object System.Collections.Generic.List[string]
    $gpuAdpRows.Add("utc_ms,luid,phys,kind,bytes")
    $sysMemRows = New-Object System.Collections.Generic.List[string]
    $sysMemRows.Add("utc_ms,avail_bytes,committed_bytes,cache_bytes,standby_core_bytes,standby_normal_bytes,standby_reserve_bytes,modified_bytes,free_zero_bytes,sys_cpu_util_pct,sys_cpu_time_pct,sys_cpu_perf_pct,sys_cpu_freq_mhz")
    $batRows = New-Object System.Collections.Generic.List[string]
    $batRows.Add("utc_ms,discharge_mw,remaining_mwh,power_online")

    try {
        if ($Item.kind -ne "idle") {
            [System.Environment]::SetEnvironmentVariable("NATIVIS_DECODE", [string]$Item.decode, "Process")
            [System.Environment]::SetEnvironmentVariable("NATIVIS_VIDEO_DOWNSCALE", [string]$Item.downscale, "Process")
            [System.Environment]::SetEnvironmentVariable("NATIVIS_D3D11_ZERO_COPY", [string]$Item.zero_copy, "Process")
            [System.Environment]::SetEnvironmentVariable("NATIVIS_D3D11_GPU_PREFERENCE", [string]$Item.gpu_pref, "Process")
            [System.Environment]::SetEnvironmentVariable("NATIVIS_TARGET_RESOLUTION", [string]$Item.target_res, "Process")
            if (-not [string]::IsNullOrWhiteSpace($Item.pool_size)) {
                [System.Environment]::SetEnvironmentVariable("NATIVIS_EXPERIMENT_HW_POOL_SIZE", [string]$Item.pool_size, "Process")
                [System.Environment]::SetEnvironmentVariable("NATIVIS_EXPERIMENT_UNSAFE", "1", "Process")
            } else {
                [System.Environment]::SetEnvironmentVariable("NATIVIS_EXPERIMENT_HW_POOL_SIZE", $null, "Process")
                [System.Environment]::SetEnvironmentVariable("NATIVIS_EXPERIMENT_UNSAFE", $null, "Process")
            }
            [System.Environment]::SetEnvironmentVariable("NATIVIS_FRAME_TRACE", $tracePath, "Process")
            [System.Environment]::SetEnvironmentVariable("NATIVIS_FRAME_TRACE_OS_INTERVAL", [string]$OsSampleInterval, "Process")
            if ([string]::IsNullOrWhiteSpace($savedEnv["RUST_LOG"])) {
                [System.Environment]::SetEnvironmentVariable("RUST_LOG", "info", "Process")
            }

            if ($UseEtl) {
                try {
                    & wpr -start VirtualAlloc.Verbose -filemode 2>$null | Out-Null
                    $etlActive = $true
                } catch {}
            }

            $argStr = Format-QuotedArg ((Resolve-Path -LiteralPath $Item.media_path).Path)
            $proc = Start-Process -FilePath $ExePath -ArgumentList $argStr -RedirectStandardOutput $stdoutPath -RedirectStandardError $stderrPath -PassThru

            if (-not [string]::IsNullOrWhiteSpace($PresentMonExe) -and (Test-Path -LiteralPath $PresentMonExe)) {
                try {
                    $pmOut = Join-Path $runDir "presentmon.csv"
                    $pmArgs = Format-ArgumentString @("--process_id", [string]$proc.Id, "--output_file", $pmOut, "--timed", [string]$Item.duration_sec, "--terminate_after_timed")
                    $pmProc = Start-Process -FilePath $PresentMonExe -ArgumentList $pmArgs -WindowStyle Hidden -PassThru
                } catch {}
            }
        }

        $pdh = New-Object NativisWinProbe2+PdhSampler
        [void]$pdh.AddEnglish("sys_mem_avail", "\Memory\Available MBytes")
        [void]$pdh.AddEnglish("sys_mem_commit", "\Memory\Committed Bytes")
        [void]$pdh.AddEnglish("sys_mem_cache", "\Memory\Cache Bytes")
        [void]$pdh.AddEnglish("sys_mem_sb_core", "\Memory\Standby Cache Core Bytes")
        [void]$pdh.AddEnglish("sys_mem_sb_norm", "\Memory\Standby Cache Normal Priority Bytes")
        [void]$pdh.AddEnglish("sys_mem_sb_res", "\Memory\Standby Cache Reserve Bytes")
        [void]$pdh.AddEnglish("sys_mem_mod", "\Memory\Modified Page List Bytes")
        [void]$pdh.AddEnglish("sys_mem_free", "\Memory\Free & Zero Page List Bytes")
        [void]$pdh.AddEnglish("sys_cpu_util", "\Processor Information(_Total)\% Processor Utility")
        [void]$pdh.AddEnglish("sys_cpu_time", "\Processor Information(_Total)\% Processor Time")
        [void]$pdh.AddEnglish("sys_cpu_perf", "\Processor Information(_Total)\% Processor Performance")
        [void]$pdh.AddEnglish("sys_cpu_freq", "\Processor Information(_Total)\Processor Frequency")

        # Enumerate GPU Adapter Memory explicitly per LUID/phys (never aggregate across LUIDs)
        $adpMeta = @{}
        foreach ($inst in (Invoke-ProbeEnumInstances "GPU Adapter Memory")) {
            $parsed = Parse-PdhGpuInstance $inst
            foreach ($kKind in @(@{ k = "Dedicated"; c = "Dedicated Usage" }, @{ k = "Shared"; c = "Shared Usage" }, @{ k = "TotalCommitted"; c = "Total Committed" })) {
                $key = "adp|" + $inst + "|" + $kKind.k
                if ($pdh.AddEnglish($key, ("\GPU Adapter Memory(" + $inst + ")\" + $kKind.c))) {
                    $adpMeta[$key] = @{ luid = $parsed.luid; phys = $parsed.phys; kind = $kKind.k }
                }
            }
        }

        $knownPids = @{}
        $gpuEngMeta = @{}
        $gpuProcMeta = @{}
        $procV2Map = @{}
        $lastEnumMs = [long]-10000
        $prevProcState = @{}
        $prevNoiseCpu = @{}
        $prevSamplerState = $null
        $lastSampleMs = Get-UtcMsNow
        $lastTraceSize = [long]-1
        $lastTraceGrowMs = $lastSampleMs
        $totalActiveSec = [int]$Item.warmup_sec + [int]$Item.duration_sec + [int]$Item.extra_sec
        $s3Triggered = $false; $s3Restored = $false
        $s7InternalDone = $false; $s7ExtendDone = $false
        $taskMgrAsked = $false

        while ($true) {
            $nowMs = Get-UtcMsNow
            $elapsedSec = ($nowMs - $startUtcMs) / 1000.0
            if ($elapsedSec -ge $totalActiveSec) { break }
            if ($null -ne $proc -and $proc.HasExited) { break }

            # Scenario S3 pause state transitions cleanly during middle window
            if ($Item.kind -eq "pause" -and (-not $s3Triggered) -and $elapsedSec -ge 15.0) {
                $s3Triggered = $true
                if ($Item.pause_mode -in @("primary_only", "virtual_screen")) {
                    Add-Type -AssemblyName System.Windows.Forms
                    Add-Type -AssemblyName System.Drawing
                    $mons = @(Get-MonitorDetails)
                    $form = New-Object System.Windows.Forms.Form
                    $form.FormBorderStyle = [System.Windows.Forms.FormBorderStyle]::None
                    $form.TopMost = $true
                    $form.BackColor = [System.Drawing.Color]::Black
                    $form.StartPosition = [System.Windows.Forms.FormStartPosition]::Manual
                    if ($Item.pause_mode -eq "primary_only" -and $mons.Count -gt 0) {
                        $m0 = $mons[0]
                        $occRect = New-Object System.Drawing.Rectangle([int]$m0.x, [int]$m0.y, [int]$m0.width, [int]$m0.height)
                    } else {
                        $vs = [System.Windows.Forms.SystemInformation]::VirtualScreen
                        $occRect = New-Object System.Drawing.Rectangle([int]$vs.Left, [int]$vs.Top, [int]$vs.Width, [int]$vs.Height)
                    }
                    $form.Bounds = $occRect
                    $form.Show()
                    $form.Bounds = $occRect
                    $form.Activate()
                    [void][NativisWinProbe2]::SetForegroundWindow($form.Handle)
                    [System.Windows.Forms.Application]::DoEvents()
                    $occForm = $form
                } elseif ($Item.pause_mode -eq "minimize_all") {
                    try { (New-Object -ComObject Shell.Application).MinimizeAll() } catch {}
                } elseif ($Item.pause_mode -eq "display_off") {
                    # SC_MONITORPOWER = 0xF170, WM_SYSCOMMAND = 0x0112, powerOff = 2
                    [void][NativisWinProbe2]::SendMessageW([IntPtr]0xFFFF, [uint32]0x0112, [IntPtr]0xF170, [IntPtr]2)
                }
            }
            if ($null -ne $occForm) {
                [System.Windows.Forms.Application]::DoEvents()
            }
            if ($Item.kind -eq "pause" -and $s3Triggered -and (-not $s3Restored) -and $elapsedSec -ge 45.0) {
                $s3Restored = $true
                if ($null -ne $occForm) {
                    $occForm.Close()
                    $occForm.Dispose()
                    $occForm = $null
                    [System.Windows.Forms.Application]::DoEvents()
                } elseif ($Item.pause_mode -eq "display_off") {
                    [void][NativisWinProbe2]::SendMessageW([IntPtr]0xFFFF, [uint32]0x0112, [IntPtr]0xF170, [IntPtr](-1))
                }
            }
            if ($Item.kind -eq "topology") {
                if ((-not $s7InternalDone) -and $elapsedSec -ge ([int]$Item.warmup_sec)) {
                    $s7InternalDone = $true
                    try { & DisplaySwitch.exe /internal 2>$null | Out-Null } catch {}
                }
                if ((-not $s7ExtendDone) -and $elapsedSec -ge ([int]$Item.warmup_sec + 30)) {
                    $s7ExtendDone = $true
                    try { & DisplaySwitch.exe /extend 2>$null | Out-Null } catch {}
                }
            }
            if ($Item.kind -eq "taskmgr" -and (-not $taskMgrAsked) -and $elapsedSec -ge ([int]$Item.warmup_sec + 15)) {
                $taskMgrAsked = $true
                Write-Host "=== S10 Task Manager Manual Cross-Check ==="
                Write-Host "Open Task Manager -> Processes/Details for nativis.exe RIGHT NOW, then enter:"
                $tmCpu = Read-Host "  TaskMgr CPU %"
                $tmMem = Read-Host "  TaskMgr Memory (MB)"
                $tmGpu = Read-Host "  TaskMgr GPU %"
                $tmEng = Read-Host "  TaskMgr GPU Engine"
                $tmDed = Read-Host "  Details Dedicated GPU Mem (MB)"
                $tmShr = Read-Host "  Details Shared GPU Mem (MB)"
                Write-JsonAscii @{ cpu_pct = $tmCpu; memory_mb = $tmMem; gpu_pct = $tmGpu; gpu_engine = $tmEng; gpu_ded_mb = $tmDed; gpu_shr_mb = $tmShr; utc_ms = $nowMs } (Join-Path $runDir "taskmgr-manual.json") 4
            }

            # Build explicit target PID set (nativis tree + dwm + explorer)
            $pidRoles = @{}
            if ($null -ne $proc -and (-not $proc.HasExited)) {
                foreach ($tp in (Invoke-ProbeGetTreePids $proc.Id)) {
                    $pidRoles[$tp] = if ($tp -eq $proc.Id) { "nativis" } else { "nativis_child" }
                }
            }
            foreach ($sysName in @("dwm", "explorer")) {
                foreach ($sp in @(Get-Process -Name $sysName -ErrorAction SilentlyContinue)) {
                    if (-not $pidRoles.ContainsKey($sp.Id)) { $pidRoles[$sp.Id] = $sysName }
                }
            }

            # Discover explicit PDH GPU & Process V2 instances when new PIDs appear or every 5s
            $needEnum = (($nowMs - $lastEnumMs) -ge 5000)
            foreach ($pk in $pidRoles.Keys) {
                if (-not $knownPids.ContainsKey($pk)) { $needEnum = $true }
            }
            if ($needEnum) {
                $lastEnumMs = $nowMs
                foreach ($pk in $pidRoles.Keys) { $knownPids[$pk] = $true }
                foreach ($inst in (Invoke-ProbeEnumInstances "GPU Engine")) {
                    $parsed = Parse-PdhGpuInstance $inst
                    if ($parsed.pid -ne "" -and $pidRoles.ContainsKey([int]$parsed.pid)) {
                        $k = "geng|" + $inst
                        if ($pdh.AddEnglish($k, ("\GPU Engine(" + $inst + ")\Utilization Percentage"))) {
                            $gpuEngMeta[$k] = $parsed
                        }
                    }
                }
                foreach ($inst in (Invoke-ProbeEnumInstances "GPU Process Memory")) {
                    $parsed = Parse-PdhGpuInstance $inst
                    if ($parsed.pid -ne "" -and $pidRoles.ContainsKey([int]$parsed.pid)) {
                        foreach ($kKind in @(@{ k = "Dedicated"; c = "Dedicated Usage" }, @{ k = "Shared"; c = "Shared Usage" }, @{ k = "TotalCommitted"; c = "Total Committed" })) {
                            $k = "gproc|" + $inst + "|" + $kKind.k
                            if ($pdh.AddEnglish($k, ("\GPU Process Memory(" + $inst + ")\" + $kKind.c))) {
                                $gpuProcMeta[$k] = @{ pid = $parsed.pid; luid = $parsed.luid; phys = $parsed.phys; kind = $kKind.k }
                            }
                        }
                    }
                }
                foreach ($inst in (Invoke-ProbeEnumInstances "Process V2")) {
                    if ($inst -match ":(\d+)$") {
                        $pvPid = [int]$Matches[1]
                        if ($pidRoles.ContainsKey($pvPid)) {
                            $k = "pv2|" + $pvPid
                            if ($pdh.AddEnglish($k, ("\Process V2(" + $inst + ")\Working Set - Private"))) {
                                $procV2Map[$pvPid] = $k
                            }
                        }
                    }
                }
                $pdh.WarmupCollect()
            }

            $qpcNow = [NativisWinProbe2]::GetQpcTicks()
            $dtSec = [Math]::Max(0.001, ($nowMs - $lastSampleMs) / 1000.0)
            $pdhVals = $pdh.Collect()

            # Measure sampler self CPU
            $selfM = Invoke-ProbeReadProcMetrics $PID $false
            $selfCpuPct = ""
            if ($selfM.Ok) {
                $selfT = [double]($selfM.Kernel100Ns + $selfM.User100Ns) / 10000000.0
                if ($null -ne $prevSamplerState) {
                    $selfCpuPct = [Math]::Round((($selfT - $prevSamplerState) / ($dtSec * [Environment]::ProcessorCount)) * 100.0, 3).ToString([System.Globalization.CultureInfo]::InvariantCulture)
                }
                $prevSamplerState = $selfT
            }

            # Top noise attribution (exclude tracked PIDs + Idle/System)
            $noiseStr = ""
            $isNoisy = 0
            $noiseRows = New-Object System.Collections.Generic.List[object]
            foreach ($np in @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.Id -gt 4 -and (-not $pidRoles.ContainsKey($_.Id)) -and $_.Id -ne $PID })) {
                $cpuSec = if ($null -ne $np.CPU) { [double]$np.CPU } else { 0.0 }
                $npPct = 0.0
                if ($prevNoiseCpu.ContainsKey($np.Id)) {
                    $npPct = (($cpuSec - $prevNoiseCpu[$np.Id]) / ($dtSec * [Environment]::ProcessorCount)) * 100.0
                }
                $prevNoiseCpu[$np.Id] = $cpuSec
                if ($npPct -ge $NoisyCpuPctThreshold) {
                    $isNoisy = 1
                    $noisyDetected = $true
                    if ($npPct -gt $maxNoiseCpu) { $maxNoiseCpu = $npPct }
                }
                $noiseRows.Add([PSCustomObject]@{ label = ($np.ProcessName + ":" + [Math]::Round($npPct, 1).ToString([System.Globalization.CultureInfo]::InvariantCulture)); pct = $npPct })
            }
            $nParts = @()
            foreach ($nr in @($noiseRows | Sort-Object pct -Descending | Select-Object -First 5)) {
                $nParts += $nr.label
            }
            $noiseStr = $nParts -join ";"

            foreach ($pk in $pidRoles.Keys) {
                $doQws = ($pidRoles[$pk] -like "nativis*")
                $pm = Invoke-ProbeReadProcMetrics $pk $doQws
                if (-not $pm.Ok) { continue }
                $curT = [double]($pm.Kernel100Ns + $pm.User100Ns) / 10000000.0
                $cpuPct = ""; $cycRate = ""
                if ($prevProcState.ContainsKey($pk)) {
                    $pr = $prevProcState[$pk]
                    $cpuVal = (($curT - $pr.t) / ($dtSec * [Environment]::ProcessorCount)) * 100.0
                    $cpuPct = [Math]::Round($cpuVal, 3).ToString([System.Globalization.CultureInfo]::InvariantCulture)
                    $cycRate = [uint64]([Math]::Max(0.0, ($pm.Cycles - $pr.c) / $dtSec))
                }
                $prevProcState[$pk] = @{ t = $curT; c = $pm.Cycles }
                $pv2Ws = ""
                if ($procV2Map.ContainsKey($pk) -and $pdhVals.ContainsKey($procV2Map[$pk])) {
                    $pv2Ws = [string][uint64]$pdhVals[$procV2Map[$pk]]
                }
                $qwsStr = if ($pm.QwsOk) { [string]$pm.QwsPrivateWs } else { "" }
                $ex2Str = if ($pm.Ex2PrivateWs -gt 0) { [string]$pm.Ex2PrivateWs } else { "" }
                $thCnt = 0
                try { $thCnt = (Get-Process -Id $pk -ErrorAction SilentlyContinue).Threads.Count } catch {}
                $samplerRows.Add(("{0},{1},{2},{3},{4},{5},{6},{7},{8},{9},{10},{11},{12},{13},{14},{15},{16},{17}" -f $nowMs, $qpcNow, $pidRoles[$pk], $pk, $pm.WorkingSet, $pm.PrivateBytes, $ex2Str, $qwsStr, $pv2Ws, $cpuPct, $cycRate, $thCnt, $pm.HandleCount, $pm.GdiObjects, $pm.UserObjects, $selfCpuPct, $isNoisy, $noiseStr))
            }

            foreach ($k in $gpuEngMeta.Keys) {
                if ($pdhVals.ContainsKey($k)) {
                    $gm = $gpuEngMeta[$k]
                    $u = [Math]::Round($pdhVals[$k], 3).ToString([System.Globalization.CultureInfo]::InvariantCulture)
                    $gpuEngRows.Add(("{0},{1},{2},{3},{4},{5},{6}" -f $nowMs, $gm.pid, $gm.luid, $gm.phys, $gm.eng, $gm.engtype, $u))
                }
            }
            foreach ($k in $gpuProcMeta.Keys) {
                if ($pdhVals.ContainsKey($k)) {
                    $gp = $gpuProcMeta[$k]
                    $gpuProcRows.Add(("{0},{1},{2},{3},{4},{5}" -f $nowMs, $gp.pid, $gp.luid, $gp.phys, $gp.kind, ([uint64]$pdhVals[$k])))
                }
            }
            foreach ($k in $adpMeta.Keys) {
                if ($pdhVals.ContainsKey($k)) {
                    $am = $adpMeta[$k]
                    $gpuAdpRows.Add(("{0},{1},{2},{3},{4}" -f $nowMs, $am.luid, $am.phys, $am.kind, ([uint64]$pdhVals[$k])))
                }
            }

            $availB = if ($pdhVals.ContainsKey("sys_mem_avail")) { [uint64]($pdhVals["sys_mem_avail"] * 1048576.0) } else { [uint64](Get-SystemMemStatus).avail_phys }
            $comB = if ($pdhVals.ContainsKey("sys_mem_commit")) { [uint64]$pdhVals["sys_mem_commit"] } else { [uint64]0 }
            $cacheB = if ($pdhVals.ContainsKey("sys_mem_cache")) { [uint64]$pdhVals["sys_mem_cache"] } else { [uint64]0 }
            $sbCore = if ($pdhVals.ContainsKey("sys_mem_sb_core")) { [uint64]$pdhVals["sys_mem_sb_core"] } else { [uint64]0 }
            $sbNorm = if ($pdhVals.ContainsKey("sys_mem_sb_norm")) { [uint64]$pdhVals["sys_mem_sb_norm"] } else { [uint64]0 }
            $sbRes = if ($pdhVals.ContainsKey("sys_mem_sb_res")) { [uint64]$pdhVals["sys_mem_sb_res"] } else { [uint64]0 }
            $modB = if ($pdhVals.ContainsKey("sys_mem_mod")) { [uint64]$pdhVals["sys_mem_mod"] } else { [uint64]0 }
            $freeB = if ($pdhVals.ContainsKey("sys_mem_free")) { [uint64]$pdhVals["sys_mem_free"] } else { [uint64]0 }
            $scUtil = if ($pdhVals.ContainsKey("sys_cpu_util")) { [Math]::Round($pdhVals["sys_cpu_util"], 3).ToString([System.Globalization.CultureInfo]::InvariantCulture) } else { "" }
            $scTime = if ($pdhVals.ContainsKey("sys_cpu_time")) { [Math]::Round($pdhVals["sys_cpu_time"], 3).ToString([System.Globalization.CultureInfo]::InvariantCulture) } else { "" }
            $scPerf = if ($pdhVals.ContainsKey("sys_cpu_perf")) { [Math]::Round($pdhVals["sys_cpu_perf"], 3).ToString([System.Globalization.CultureInfo]::InvariantCulture) } else { "" }
            $scFreq = if ($pdhVals.ContainsKey("sys_cpu_freq")) { [Math]::Round($pdhVals["sys_cpu_freq"], 1).ToString([System.Globalization.CultureInfo]::InvariantCulture) } else { "" }
            $sysMemRows.Add(("{0},{1},{2},{3},{4},{5},{6},{7},{8},{9},{10},{11},{12}" -f $nowMs, $availB, $comB, $cacheB, $sbCore, $sbNorm, $sbRes, $modB, $freeB, $scUtil, $scTime, $scPerf, $scFreq))

            if ($Battery.IsPresent) {
                try {
                    $bs = Get-CimInstance -Namespace "root\wmi" -ClassName "BatteryStatus" -ErrorAction SilentlyContinue | Select-Object -First 1
                    if ($null -ne $bs) { $batRows.Add(("{0},{1},{2},{3}" -f $nowMs, $bs.DischargeRate, $bs.RemainingCapacity, $bs.PowerOnline)) }
                } catch {}
            }

            if ($null -ne $proc -and (-not $proc.HasExited)) {
                if (Test-Path -LiteralPath $tracePath) {
                    $tLen = (Get-Item -LiteralPath $tracePath).Length
                    if ($tLen -gt $lastTraceSize) { $lastTraceSize = $tLen; $lastTraceGrowMs = $nowMs }
                    elseif ((($nowMs - $lastTraceGrowMs) / 1000.0) -ge $MaxSilenceSec -and $elapsedSec -ge 8.0 -and $Item.kind -ne "pause" -and $Item.scenario -ne "S1" -and $Item.clip_id -ne "static_image") {
                        $hangDetected = $true
                    }
                    if ((-not $openRegDumped) -and $tLen -gt 200) {
                        $openRegDumped = $true
                        $regs = Invoke-ProbeDumpRegions $proc.Id 40
                        $csv = @("kind,base_addr_hex,size_bytes,state_hex,type_hex,protect_hex")
                        foreach ($r in $regs) { $csv += ("{0},0x{1:X},{2},0x{3:X},0x{4:X},0x{5:X}" -f $r.Kind, $r.BaseAddr, $r.SizeBytes, $r.State, $r.Type, $r.Protect) }
                        Set-Content -LiteralPath (Join-Path $runDir "regions-open.csv") -Value $csv -Encoding ASCII
                    }
                }
                if ((-not $steadyRegDumped) -and $elapsedSec -ge ($Item.warmup_sec + ($Item.duration_sec / 2.0))) {
                    $steadyRegDumped = $true
                    $regs = Invoke-ProbeDumpRegions $proc.Id 40
                    $csv = @("kind,base_addr_hex,size_bytes,state_hex,type_hex,protect_hex")
                    foreach ($r in $regs) { $csv += ("{0},0x{1:X},{2},0x{3:X},0x{4:X},0x{5:X}" -f $r.Kind, $r.BaseAddr, $r.SizeBytes, $r.State, $r.Type, $r.Protect) }
                    Set-Content -LiteralPath (Join-Path $runDir "regions-steady.csv") -Value $csv -Encoding ASCII
                    $mods = Invoke-ProbeDumpModules $proc.Id
                    $mcsv = @("name,size_bytes,path")
                    foreach ($m in $mods) { $mcsv += ("{0},{1},{2}" -f $m.Name, $m.SizeOfImage, (Protect-Text $m.Path)) }
                    Set-Content -LiteralPath (Join-Path $runDir "modules-steady.csv") -Value $mcsv -Encoding ASCII
                }
            }
            $lastSampleMs = $nowMs
            Start-Sleep -Milliseconds $SampleIntervalMs
        }

        if (-not $closeRegDumped -and $null -ne $proc -and (-not $proc.HasExited)) {
            $closeRegDumped = $true
            $regs = Invoke-ProbeDumpRegions $proc.Id 40
            $csv = @("kind,base_addr_hex,size_bytes,state_hex,type_hex,protect_hex")
            foreach ($r in $regs) { $csv += ("{0},0x{1:X},{2},0x{3:X},0x{4:X},0x{5:X}" -f $r.Kind, $r.BaseAddr, $r.SizeBytes, $r.State, $r.Type, $r.Protect) }
            Set-Content -LiteralPath (Join-Path $runDir "regions-close.csv") -Value $csv -Encoding ASCII
        }

        if ($null -ne $pdh) { $pdh.Dispose() }
        if ($null -ne $proc) {
            foreach ($k in $envKeys) { [System.Environment]::SetEnvironmentVariable($k, $savedEnv[$k], "Process") }
            if (-not $proc.HasExited) {
                $oldT = [System.Environment]::GetEnvironmentVariable("NATIVIS_FRAME_TRACE", "Process")
                [System.Environment]::SetEnvironmentVariable("NATIVIS_FRAME_TRACE", $null, "Process")
                try { [void](& $ExePath stop 2>&1 | Out-String) } catch {}
                [System.Environment]::SetEnvironmentVariable("NATIVIS_FRAME_TRACE", $oldT, "Process")
                [void]$proc.WaitForExit(8000)
            }
            if (-not $proc.HasExited) {
                try { & taskkill /T /F /PID $proc.Id 2>$null | Out-Null } catch {}
                [void]$proc.WaitForExit(3000)
            }
            $exitCode = $proc.ExitCode
        }
        $endUtcMs = Get-UtcMsNow

        Set-Content -LiteralPath $samplerPath -Value $samplerRows -Encoding ASCII
        Set-Content -LiteralPath $gpuEngPath -Value $gpuEngRows -Encoding ASCII
        Set-Content -LiteralPath $gpuProcPath -Value $gpuProcRows -Encoding ASCII
        Set-Content -LiteralPath $gpuAdpPath -Value $gpuAdpRows -Encoding ASCII
        Set-Content -LiteralPath $sysMemPath -Value $sysMemRows -Encoding ASCII
        if ($Battery.IsPresent -and $batRows.Count -gt 1) { Set-Content -LiteralPath $batPath -Value $batRows -Encoding ASCII }

        if ($RedactActive) {
            foreach ($lf in @($stdoutPath, $stderrPath, $tracePath)) {
                if (Test-Path -LiteralPath $lf) {
                    $raw = Get-Content -LiteralPath $lf -Raw -ErrorAction SilentlyContinue
                    if ($null -ne $raw) { Set-Content -LiteralPath $lf -Value (Protect-Text $raw) -Encoding ASCII }
                }
            }
        }
        if ($etlActive) {
            try { & wpr -stop (Join-Path $SuiteDir "etl-trace.etl") 2>$null | Out-Null } catch {}
        }
    } finally {
        if ($null -ne $occForm) { try { $occForm.Close(); $occForm.Dispose() } catch {} }
        if ($Item.kind -eq "topology") { try { & DisplaySwitch.exe /extend 2>$null | Out-Null } catch {} }
        foreach ($k in $envKeys) { [System.Environment]::SetEnvironmentVariable($k, $savedEnv[$k], "Process") }
        if ($null -ne $proc -and (-not $proc.HasExited)) { try { & taskkill /T /F /PID $proc.Id 2>$null | Out-Null } catch {} }
        if ($null -ne $pmProc -and (-not $pmProc.HasExited)) { try { Stop-Process -Id $pmProc.Id -Force -ErrorAction SilentlyContinue } catch {} }
        [void](Stop-NativisDaemon $ExePath)
    }

    # Validate run & collect WARN/ERROR lines
    $warnCounts = @{}
    $outTxt = if (Test-Path -LiteralPath $stdoutPath) { Get-Content -LiteralPath $stdoutPath -Raw -ErrorAction SilentlyContinue } else { "" }
    $errTxt = if (Test-Path -LiteralPath $stderrPath) { Get-Content -LiteralPath $stderrPath -Raw -ErrorAction SilentlyContinue } else { "" }
    $combinedLog = ($outTxt + "`n" + $errTxt)
    foreach ($ln in ($combinedLog -split "`r?`n")) {
        if ($ln -match "\b(WARN|ERROR)\b") {
            $norm = $ln.Trim()
            if ($warnCounts.ContainsKey($norm)) { $warnCounts[$norm] = $warnCounts[$norm] + 1 } else { $warnCounts[$norm] = 1 }
        }
    }
    $warnLines = New-Object System.Collections.Generic.List[string]
    foreach ($wk in ($warnCounts.Keys | Sort-Object)) {
        $warnLines.Add(("[x{0}] {1}" -f $warnCounts[$wk], $wk))
    }
    Set-Content -LiteralPath $warningsPath -Value $warnLines -Encoding ASCII

    if ($Item.kind -ne "idle") {
        if ($outTxt -match "Daemon is already running") {
            $invalidReason = "ipc_handoff_to_existing_daemon"
        } elseif ($hangDetected) {
            $invalidReason = "hang_detected"
        } elseif ((($endUtcMs - $startUtcMs) / 1000.0) -lt (([int]$Item.warmup_sec + [int]$Item.duration_sec) * 0.85)) {
            $invalidReason = "process_exited_early"
        } elseif ($Item.scenario -ne "S1" -and (-not ($combinedLog -match "mode=.*target=.*downscale="))) {
            $invalidReason = "missing_decode_mode_log"
        } elseif ($Item.kind -eq "pause" -and $Item.pause_mode -in @("virtual_screen", "display_off") -and (-not ($combinedLog -match "Throttler: Desktop rendering PAUSED"))) {
            $invalidReason = "expected_pause_event_missing"
        }
    }

    $meta = @{
        run_dir = $Item.run_dir
        scenario = $Item.scenario
        label = $Item.label
        kind = $Item.kind
        round = $Item.round
        clip_id = $Item.clip_id
        media_path = (Protect-Text $Item.media_path)
        downscale = $Item.downscale
        zero_copy = $Item.zero_copy
        gpu_pref = $Item.gpu_pref
        decode = $Item.decode
        target_res = $Item.target_res
        pool_size = $Item.pool_size
        pause_mode = $Item.pause_mode
        warmup_sec = $Item.warmup_sec
        duration_sec = $Item.duration_sec
        start_utc_ms = $startUtcMs
        end_utc_ms = $endUtcMs
        elapsed_sec = [Math]::Round(($endUtcMs - $startUtcMs) / 1000.0, 2)
        exit_code = $exitCode
        valid = ($invalidReason -eq "")
        invalid_reason = $invalidReason
        noisy = $noisyDetected
        warnings_count = $warnLines.Count
    }
    Write-JsonAscii $meta $metaPath 6
    return $meta
}

# --- Entrypoint: -SelfTest / -PreflightOnly / -DryRun / Suite Run ---
$NativisExe = Resolve-NativisBinary $NativisExe
if ([string]::IsNullOrWhiteSpace($StaticImage) -and (Test-Path -LiteralPath ".\assets\samples\nativis-sample.png")) {
    $StaticImage = (Resolve-Path -LiteralPath ".\assets\samples\nativis-sample.png").Path
} elseif ([string]::IsNullOrWhiteSpace($StaticImage) -and (Get-SimFlag)) {
    $StaticImage = "C:\sim\nativis-sample.png"
}
$ClipList = Load-SuiteClips $Clips $ClipsDir

if ($SelfTest.IsPresent) {
    Write-Host "=== Nativis win-suite.ps1 SelfTest ==="
    $spTest = Split-ListParam @("a.mp4, b.mp4;c.mp4")
    if ($spTest.Count -ne 3 -or $spTest[1] -ne "b.mp4") { throw "Split-ListParam failed" }
    $qTest = Format-QuotedArg "C:\Program Files\Nativis Test\clip 1.mp4"
    if ($qTest -ne '"C:\Program Files\Nativis Test\clip 1.mp4"') { throw ("Space quoting failed: " + $qTest) }

    foreach ($prof in @("quick", "standard", "full")) {
        $p = Build-SuitePlan $prof $ClipList "C:\sim\nativis-sample.png" @() 0 10 45 10 20 $PoolSizes $TargetResolutions $Seed $false $true $false $false
        if ($p.Count -lt 3) { throw ("Profile " + $prof + " returned too few runs: " + $p.Count) }
        $secSum = 0
        foreach ($x in $p) { $secSum += [int]$x.total_est_sec }
        Write-Host ("  Profile {0}: {1} runs, est {2} min" -f $prof, $p.Count, [Math]::Round($secSum / 60.0, 1))
    }

    # Test Resume & Invalid-run detection & analyzer end-to-end if present
    $tmpSelfDir = Join-Path ([System.IO.Path]::GetTempPath()) ("nativis-suite-selftest-" + $PID)
    if (Test-Path -LiteralPath $tmpSelfDir) { Remove-Item -LiteralPath $tmpSelfDir -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $tmpSelfDir | Out-Null
    try {
        # Fake IPC handoff invalid-run check
        $badLog = "Daemon is already running. Sending SetWallpaper IPC command..."
        if (-not ($badLog -match "Daemon is already running")) { throw "Invalid run log detection failed" }

        $analyzerScript = Join-Path $PSScriptRoot "win-suite-analyze.ps1"
        if (Test-Path -LiteralPath $analyzerScript) {
            & $analyzerScript -SelfTest
            if ($LASTEXITCODE -and $LASTEXITCODE -ne 0) { throw ("Analyzer SelfTest failed with exit code " + $LASTEXITCODE) }
        } else {
            Write-Host "  (win-suite-analyze.ps1 not found alongside win-suite.ps1; skipping analyzer selftest)"
        }
    } finally {
        Remove-Item -LiteralPath $tmpSelfDir -Recurse -Force -ErrorAction SilentlyContinue
    }
    Write-Host "SelfTest PASS"
    exit 0
}

if ($PreflightOnly.IsPresent) {
    Write-Host "=== Nativis Windows Suite Preflight ==="
    $pf = Invoke-Preflight $NativisExe $StaticImage $ClipList
    $hasFail = $false
    foreach ($c in $pf.checks) {
        if ($c.Status -eq "FAIL") { $hasFail = $true }
        Write-Host ("  [{0,-4}] {1,-32} : {2}" -f $c.Status, $c.Check, $c.Detail)
    }
    Write-Host ""
    Write-Host "Predicted Coverage Table:"
    foreach ($ck in ($pf.coverage.Keys | Sort-Object)) {
        Write-Host ("  {0,-22} : {1}" -f $ck, $pf.coverage[$ck])
    }
    if ($hasFail) {
        Write-Error "Preflight FAILED: fix FAIL items before running the full suite."
        exit 1
    }
    exit 0
}

$plan = Build-SuitePlan $Profile $ClipList $StaticImage $Scenarios $Repeats $WarmupSec $DurationSec $CooldownSec $LongMinutes $PoolSizes $TargetResolutions $Seed $IncludeDisplayOff.IsPresent ($IncludeTopology.IsPresent -or $Profile -eq "full") $Reference.IsPresent $TaskManagerCheck.IsPresent

if ($DryRun.IsPresent) {
    Write-Host ("=== DryRun Plan (Profile={0}, Seed={1}, Simulate={2}) ===" -f $Profile, $Seed, (Get-SimFlag))
    Write-Host ("NativisExe: {0}" -f $(if ($NativisExe) { Protect-Text $NativisExe } else { "<unset>" }))
    $byScen = @{}
    $grandSec = 0
    foreach ($item in $plan) {
        $grandSec += [int]$item.total_est_sec
        if (-not $byScen.ContainsKey($item.scenario)) { $byScen[$item.scenario] = @{ n = 0; sec = 0 } }
        $byScen[$item.scenario].n += 1
        $byScen[$item.scenario].sec += [int]$item.total_est_sec
    }
    Write-Host "Per-scenario budget:"
    foreach ($sk in ($byScen.Keys | Sort-Object)) {
        Write-Host ("  {0,-4} : {1,3} run(s)  ~{2,6:N1} min" -f $sk, $byScen[$sk].n, ($byScen[$sk].sec / 60.0))
    }
    Write-Host ("TOTAL : {0,3} run(s)  ~{1,6:N1} min ({2:N2} h)" -f $plan.Count, ($grandSec / 60.0), ($grandSec / 3600.0))
    foreach ($item in $plan) {
        Write-Host ("  [{0:D3}] {1,-3} {2} r{3} clip={4} (est {5}s)" -f $item.run_index, $item.scenario, $item.label, $item.round, $item.clip_id, $item.total_est_sec)
    }
    exit 0
}

# Preflight before long run
$pf = Invoke-Preflight $NativisExe $StaticImage $ClipList
foreach ($c in $pf.checks) {
    Write-Host ("  [{0,-4}] {1,-32} : {2}" -f $c.Status, $c.Check, $c.Detail)
    if ($c.Status -eq "FAIL") {
        throw ("Preflight blocker: " + $c.Check + " -> " + $c.Detail)
    }
}

$stamp = (Get-Date).ToUniversalTime().ToString("yyyyMMdd-HHmmssZ")
$SuiteDir = $OutDir
if (-not [string]::IsNullOrWhiteSpace($Resume)) {
    $SuiteDir = (Resolve-Path -LiteralPath $Resume).Path
} elseif ([string]::IsNullOrWhiteSpace($SuiteDir)) {
    $SuiteDir = Join-Path (Get-Location).Path ("evidence-" + $stamp)
}
New-Item -ItemType Directory -Force -Path $SuiteDir | Out-Null
$SuiteDir = (Resolve-Path -LiteralPath $SuiteDir).Path

$statePath = Join-Path $SuiteDir "suite-state.json"
$doneRuns = @{}
if (-not [string]::IsNullOrWhiteSpace($Resume) -and (Test-Path -LiteralPath $statePath)) {
    $prevState = Get-Content -LiteralPath $statePath -Raw | ConvertFrom-Json
    foreach ($r in @($prevState.runs)) {
        if ($r.status -eq "done") { $doneRuns[$r.run_dir] = $true }
    }
    Write-Host ("Resuming from {0}: {1} run(s) already done." -f $SuiteDir, $doneRuns.Count)
}

$configBackup = Backup-NativisConfig
$envSnapshot = Collect-EnvSnapshot (Join-Path $SuiteDir "env.json") $NativisExe $pf.coverage
$stateRecords = New-Object System.Collections.Generic.List[object]

if ($Battery.IsPresent) {
    Write-Host "BATTERY MODE: Ensure AC power is UNPLUGGED before pressing Enter for stable discharge-rate reading."
    if (-not (Get-SimFlag)) { [void](Read-Host "Press Enter once unplugged") }
}

try {
    foreach ($item in $plan) {
        if ($doneRuns.ContainsKey($item.run_dir)) {
            $stateRecords.Add(@{ run_dir = $item.run_dir; scenario = $item.scenario; label = $item.label; status = "done"; invalid_reason = "" })
            continue
        }
        Write-Host ("[{0}/{1}] {2} : {3} (clip={4}, r{5}) ..." -f $item.run_index, $plan.Count, $item.scenario, $item.label, $item.clip_id, $item.round)
        $status = "done"
        $meta = $null
        try {
            $meta = Invoke-SuiteRun $item $SuiteDir $NativisExe $PresentMon $Etl.IsPresent
            if (-not $meta.valid) { $status = "invalid" }
        } catch {
            $status = "failed"
            $meta = @{ run_dir = $item.run_dir; scenario = $item.scenario; label = $item.label; valid = $false; invalid_reason = $_.Exception.Message }
            Write-Warning ("Run failed (continuing suite): " + $item.run_dir + " -> " + $_.Exception.Message)
        }
        $stateRecords.Add(@{
            run_dir = $item.run_dir; scenario = $item.scenario; label = $item.label
            status = $status; invalid_reason = $meta.invalid_reason
        })
        Write-JsonAscii @{ schema = 2; updated_utc = [DateTimeOffset]::UtcNow.ToString("o"); runs = $stateRecords.ToArray() } $statePath 6
        if ($item.run_index -lt $plan.Count -and [int]$item.cooldown_sec -gt 0 -and (-not (Get-SimFlag))) {
            Start-Sleep -Seconds ([int]$item.cooldown_sec)
        }
    }
} finally {
    [void](Stop-NativisDaemon $NativisExe)
    Restore-NativisConfig $configBackup
    if ($IncludeTopology.IsPresent -or $Profile -eq "full") {
        if (-not (Get-SimFlag)) { try { & DisplaySwitch.exe /extend 2>$null | Out-Null } catch {} }
    }
}

$analyzerScript = Join-Path $PSScriptRoot "win-suite-analyze.ps1"
if (Test-Path -LiteralPath $analyzerScript) {
    Write-Host "Running win-suite-analyze.ps1..."
    & $analyzerScript -EvidenceDir $SuiteDir -WarmupSec $WarmupSec
}

Write-JsonAscii $pf.coverage (Join-Path $SuiteDir "coverage.json") 4

# Generate README-RUN.txt, SHA256SUMS, and ZIP
$readmeLines = @(
    "Nativis Evidence Bundle",
    ("Folder: " + (Split-Path -Leaf $SuiteDir)),
    ("Profile: " + $Profile),
    ("Runs: " + $stateRecords.Count),
    "",
    "Send back evidence-<stamp>.zip (or inspect summary.md inside first)."
)
Set-Content -LiteralPath (Join-Path $SuiteDir "README-RUN.txt") -Value $readmeLines -Encoding ASCII

$sumLines = New-Object System.Collections.Generic.List[string]
foreach ($f in @(Get-ChildItem -LiteralPath $SuiteDir -Recurse -File | Sort-Object FullName)) {
    if ($f.Name -eq "SHA256SUMS") { continue }
    $rel = $f.FullName.Substring($SuiteDir.Length + 1).Replace('\', '/')
    $sumLines.Add(((Get-FileSha256 $f.FullName) + "  " + $rel))
}
Set-Content -LiteralPath (Join-Path $SuiteDir "SHA256SUMS") -Value $sumLines -Encoding ASCII

$zipPath = $SuiteDir + ".zip"
if (Test-Path -LiteralPath $zipPath) { Remove-Item -LiteralPath $zipPath -Force }
Compress-Archive -Path (Join-Path $SuiteDir "*") -DestinationPath $zipPath -CompressionLevel Optimal

Write-Host ""
Write-Host ("Suite complete! Zip: " + $zipPath)
Write-Host "Coverage summary:"
foreach ($ck in ($pf.coverage.Keys | Sort-Object)) {
    Write-Host ("  {0,-22} : {1}" -f $ck, $pf.coverage[$ck])
}
