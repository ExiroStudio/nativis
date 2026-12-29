# Nativis Evidence Suite (v2)

Comprehensive, resumable, self-validating benchmark and resource-attribution suite for **Windows 11** (`scripts/win-suite.ps1`, `scripts/win-suite-analyze.ps1`) and **Linux KDE Wayland** (`scripts/linux-suite.sh`, `scripts/linux-suite-analyze.py`), plus clip generation (`scripts/make-test-clips.sh`).

Measures what users actually observe in **Windows Task Manager** (`CPU %`, `Memory` = Private Working Set, `GPU %` + active engine, Dedicated/Shared GPU memory) and **KDE System Monitor** (`CPU %`, `RSS`, `PSS`, compositor `plasmashell` + `kwin_wayland`, DRM `fdinfo` GPU %/memory), alongside **system-wide UMA RAM delta** (`MemAvailable` / `Available MBytes`), **present cadence**, and **decoder pool behaviour**.

---

## 1. Quick Start

### Windows 11 (PowerShell 5.1, interactive shell — do NOT use `powershell -File` with comma lists)

```powershell
Set-ExecutionPolicy -Scope Process Bypass -Force

# 1. Verify counters, P/Invoke probes, and 5s launch/trace smoke test (~1 min, run FIRST)
& .\scripts\win-suite.ps1 -NativisExe .\nativis.exe -PreflightOnly

# 2. Prove full pipeline end-to-end (~8 min)
& .\scripts\win-suite.ps1 -NativisExe .\nativis.exe -Profile quick

# 3. Preview full plan and computed time budget
& .\scripts\win-suite.ps1 -NativisExe .\nativis.exe -Profile full -ClipsDir .\clips -DryRun

# 4. Run full suite
& .\scripts\win-suite.ps1 -NativisExe .\nativis.exe -Profile full -ClipsDir .\clips

# Resume an interrupted suite
& .\scripts\win-suite.ps1 -NativisExe .\nativis.exe -Profile full -ClipsDir .\clips -Resume .\evidence-<stamp>
```

### Linux (Fedora KDE Wayland + Intel iGPU / VAAPI)

```bash
# 0. Build test clips from real 4K source (run once; copy clips/ + clips-manifest.json to Windows too)
./scripts/make-test-clips.sh --src ./video4k.mp4 --out ./clips

# 1. Verify host counters, DRM fdinfo, and 5s launch/trace smoke test (~1 min)
./scripts/linux-suite.sh --preflight-only

# 2. Quick end-to-end run
./scripts/linux-suite.sh --profile quick --clips-dir ./clips

# 3. Preview full plan and computed time budget
./scripts/linux-suite.sh --profile full --clips-dir ./clips --dry-run

# 4. Run full suite (or resume)
./scripts/linux-suite.sh --profile full --clips-dir ./clips
./scripts/linux-suite.sh --profile full --clips-dir ./clips --resume ./evidence-linux-<stamp>
```

---

## 2. Scenarios & Questions Answered

| ID | Scenario | OS | Question Answered |
|---|---|---|---|
| `S0` | Idle desktop baseline (no nativis) | Win / Linux | System RAM baseline (`Available MBytes` / `MemAvailable`), compositor idle CPU/RAM (`dwm.exe` / `plasmashell` / `kwin_wayland`), GPU idle baseline |
| `S1` | Static image (`nativis-sample.png`) | Win / Linux | Fixed engine baseline cost (renderer, multi-monitor, IPC, swapchain/SHM) without video decode |
| `S2a` | Primary 4K30 matrix (readback/zero-copy/VAAPI/software x downscale x GPU pref, randomized interleaved rounds) | Win / Linux | Optimal configuration per user-visible metric and variance across repeats |
| `S2b` | Codec/resolution/fps clip matrix from `clips-manifest.json` | Win / Linux | Whether optimal decode/downscale config shifts by codec (`H.264`, `HEVC` 8/10-bit, `VP9`, `AV1`), resolution (`4K`/`1080p`), or fps (`30`/`60`) |
| `S3` | Hidden / occluded / paused states | Win / Linux | **Windows:** verifies `Throttler` pauses (`Occlusion`/`DisplayOff`), whether Private Bytes are released vs only trimmed (`SetProcessWorkingSetSize`), and resume latency (`# first_present_after_resume`). **Linux KDE Wayland:** empirically measures cost when covered by a fullscreen Wayland window (`kde-wayland` only pauses on `org.freedesktop.ScreenSaver`, not fullscreen occlusion) |
| `S4` | Forced software decode (`NATIVIS_DECODE=software`) | Win / Linux | Last-rung fallback CPU explosion, RAM delta, and whether fps holds or drops frames |
| `S5` | Target downscale resolution sweep (`2560x1440`, `1920x1080`, `1280x720`) | Win | Quality vs transfer/scale CPU+GPU cost curve |
| `S6` | Long run (`-LongMinutes` / `--long-minutes`, default 20 min) | Win / Linux | OLS linear-fit slopes (`MiB/hr`, `handles/hr`, `GDI/hr`) for Private Bytes, PWS/PSS, RSS, handles, threads, SHM, and loop-boundary behaviour |
| `S7` | Monitor topology change (`DisplaySwitch.exe /internal -> /extend` on Win; `kscreen-doctor disable/enable` on Linux, restored in `finally`/`trap`) | Win / Linux | Stale startup-bounds behaviour, swapchain/pool reallocation cost, leak/crash stability |
| `S8` | Decoder pool size sweep (`NATIVIS_EXPERIMENT_HW_POOL_SIZE`: `{20, 12, 8, 6, 5}` + `NATIVIS_EXPERIMENT_UNSAFE=1`) | Win | Minimum D3D11VA `initial_pool_size` before decode errors, frame drops, or visual corruption appear (239 MiB baseline pool lever) |
| `S9` | Reference incumbent comparison (`-Reference`, manual interactive trigger) | Win | Compares Task Manager M1-M3 numbers against Wallpaper Engine / Lively on the exact same clip |
| `S10` | Manual Task Manager cross-check (`-TaskManagerCheck`) | Win | Records human-read Task Manager columns (`taskmgr-manual.json`) alongside programmatic counters |

### Time Estimates

Wall-clock duration is **always computed from parameters** by `-DryRun` / `--dry-run`:

$$\text{Total} = \sum_{r \in \text{runs}} \left(\text{warmup}_r + \text{duration}_r + \text{cooldown}_r + \text{teardown\_margin}\right)$$

Default parameter envelopes:
- `-PreflightOnly` / `--preflight-only`: ~1 min (counter checks + 5s live launch smoke test)
- `-Profile quick`: ~4–8 min (`S0`, `S1` x1, 3–4 core `S2a` cells x1, shorter warmup/steady windows on Linux or 30s on Windows)
- `-Profile standard`: ~45–75 min (full `S0`, `S1` x2, `S2a` x3 repeats, `S2b` x2 repeats, `S3`, `S4`, plus `S5` on Windows)
- `-Profile full`: ~2.0–2.5 hr (`standard` + `S6` 2x 20-min runs + `S7` topology + `S8` pool sweep on Windows)

---

## 3. Counter Provenance (What Each Column Actually Reads)

### Windows (`scripts/win-suite.ps1`)
- **M1 CPU**:
  - `GetProcessTimes` (`user + kernel` delta / `(wall_delta * logical_processors)`) across the full `nativis.exe` process tree (`Win32_Process.ParentProcessId`), `dwm.exe`, `explorer.exe`, and the PowerShell sampler itself.
  - `QueryProcessCycleTime` deltas (`cycles/s`, frequency-independent for low-CPU comparisons).
  - `GetProcessHandleCount`, `/threads`, `GetGuiResources(GDI=0, USER=1)`.
  - System PDH: `\Processor Information(_Total)\% Processor Utility`, `% Processor Time`, `% Processor Performance`, `Processor Frequency`.
- **M2 RAM**:
  - **Dual Private Working Set** (Task Manager `Memory` column):
    1. `QueryWorkingSetEx` page walk counting pages with `Valid (bit 0) == 1 && ShareCount (bits 1..3) == 0` x OS page size.
    2. Explicit PDH instance `\Process V2(<image>:<pid>)\Working Set - Private`.
    - Cross-checked by analyzer; discrepancy `> 2%` raises `WARN`.
    - In-app `GetProcessMemoryInfo(EX2)` `PrivateWorkingSetSize == 0` emits empty column (never `0`) and logs one diagnostic notice.
  - `VirtualQueryEx` top-40 regions at open/steady/close (`MEM_PRIVATE`, `MEM_IMAGE`, `MEM_MAPPED`), automatically attributed to `decoder_pool`, `slot_bytes`, `transfer_buf`, `upload`.
  - `EnumProcessModulesEx` + `GetModuleInformation` per-DLL breakdown of `MEM_IMAGE`.
  - System PDH: `\Memory\Available MBytes`, `Committed Bytes`, `Cache Bytes`, `Standby Cache (Core/Normal/Reserve) Bytes`, `Modified Page List Bytes`, `Free & Zero Page List Bytes`.
  - **UMA System RAM Cost**: `Available_MBytes(idle S0) - Available_MBytes(steady)`.
- **M3 GPU (Explicit Non-Wildcard Instances)**:
  - Enumerated via `PdhEnumObjectItemsW` — **never** aggregated across wildcards.
  - `\GPU Engine(pid_<pid>_luid_*_phys_*_eng_*_engtype_*)\Utilization Percentage` stored long (`gpu-engine.csv`: `utc_ms,pid,luid,phys,eng,engtype,util_pct`). Task Manager `GPU %` = `max over engtype` of `sum over eng` per `(pid, luid)`.
  - `\GPU Process Memory(pid_<pid>_luid_*_phys_*)\Dedicated Usage | Shared Usage | Total Committed` stored per `(pid, luid, phys)` (`gpu-proc-mem.csv`).
  - `\GPU Adapter Memory(luid_*_phys_*)\Dedicated Usage | Shared Usage | Total Committed` stored per `(luid, phys)` (`gpu-adapter-mem.csv`).
  - Cross-checked against in-app `# dxgi_adapter ... luid=0x...` + `gpu_local_bytes`/`gpu_nonlocal_bytes` (`QueryVideoMemoryInfo`).
- **M4 Presentation / Pacing**:
  - In-app `# present_stats` per monitor per second (`calls`, `new`, `repeat`, `block_us_p50`, `block_us_p99`, `sync_interval`) and per-frame `t_present_ticks` intervals.
  - `DwmGetCompositionTimingInfo` + `EnumDisplaySettingsExW`.
  - Optional external `-PresentMon <path>` capture during steady window.
- **M5 Decoder / Pipeline**:
  - In-app `# stream_meta` (`codec_name`, `profile`, `level`, `bit_depth`, `fps`, `bitrate`, `color_range`, `color_space`, `has_b_frames`, `refs`, `decoder_initial_pool_size`, `extra_hw_frames`, `device_model`) and `# stream_counters` (`decoder_errors`, `frames_dropped`, `frames_skipped`, `get_format_fallbacks`, `max_simultaneous_slices_in_flight`).
- **M6 Power**:
  - Only active when `-Battery` is passed (`root\wmi BatteryStatus.DischargeRate` mW + `Win32_Battery`). Left empty (not `0`) on AC.

### Linux (`scripts/linux-suite.sh`)
- **M1 CPU**: `/proc/<pid>/stat` (`utime + stime` ticks -> `(delta / CLK_TCK) / (wall_dt * nproc) * 100`) and `/proc/<pid>/status` (`Threads`, `voluntary_ctxt_switches`, `nonvoluntary_ctxt_switches`), plus `/proc/stat` system CPU % and `cpufreq` MHz.
- **M2 RAM**: `/proc/<pid>/smaps_rollup` (`Rss`, `Pss`, `Pss_Anon`, `Pss_File`, `Pss_Shmem`, `Private_Dirty`) for `nativis` tree, `plasmashell`, and `sampler`; `/proc/<pid>/status` (`VmRSS`, `RssAnon`, `RssFile`, `RssShmem`) for all including `kwin_wayland`; `/proc/meminfo` (`MemAvailable`, `Cached`, `Buffers`, `Shmem`, `SwapUsed`); `/dev/shm/nativis*` inode & size (`shm.csv`).
- **M3 GPU**: Unprivileged `/proc/<pid>/fdinfo/*` (`drm-driver`, `drm-pdev`, `drm-client-id`, `drm-engine-*` ns deltas -> `%`, `drm-resident-*`, `drm-total-*`, `drm-shared-*`); `/sys/class/drm/card*/gt/gt0/{rc6_residency_ms,rps_act_freq_mhz}`; optional `intel_gpu_top -J` when installed & permitted by `perf_event_paranoid`.
- **M4/M5 Trace**: `NATIVIS_FRAME_TRACE` `schema=1` (`counter_freq_hz=1000000000`, `# present_stats` in `ShmSink::submit`, `# stream_meta`, `# stream_counters`, `# throttler` ScreenSaver pause/resume).

---

## 4. Output Directory Layout & Schemas

```
evidence-<stamp>/
  env.json              # OS, kernel/build, displays, GPU adapters/LUIDs, power plan/profile, FFmpeg decoders
  coverage.json         # Per-metric status: captured | counter_unavailable | needs_root | failed(<reason>)
  plan.json             # Exact randomized schedule & computed durations
  suite-state.json      # Resumable state: pending | done | invalid | failed per run_id
  results.csv           # One row per run (all derived M1-M6 metrics + config columns)
  results.json          # Full structured run records + Pareto dominance ladder + counter cross-checks
  summary.md            # 14-section report
  README-RUN.txt        # Short summary & sharing instructions
  SHA256SUMS            # Checksums of all files
  runs/<run_id>/
    run-meta.json       # Validity flags, invalid_reason, noisy flag, observed log modes, timestamps
    app-stdout.log      # Captured stdout/stderr of nativis (redacted by default)
    warnings.txt        # Extracted WARN/ERROR lines
    trace-frames.csv    # In-app NATIVIS_FRAME_TRACE schema=1 CSV + # comments
    sampler*.csv        # Process CPU/RAM samples (+ top-40 regions, modules, noise, system CSVs)
    gpu-*.csv           # Explicit per-instance/client GPU engine & memory samples
```

Notice `results.csv` does **not** include the misleading legacy `Unaccounted (MiB)` column; memory attribution is reported cleanly in Section 9 (`regions` + DLL modules on Windows; `smaps_rollup` + `/dev/shm` on Linux).

---

## 5. Known Limitations

1. **`PROCESS_MEMORY_COUNTERS_EX2::PrivateWorkingSetSize == 0` on older Windows 11 22H2 builds**: Microsoft added `EX2` in Sept 2023 CU (Build `22621.2361+`). On unpatched `22621` builds, the Win32 struct succeeds while leaving `PrivateWorkingSetSize` zero. `win-suite.ps1` bypasses this completely via `QueryWorkingSetEx` page walk and `\Process V2(*)\Working Set - Private`.
2. **`kwin_wayland` `/proc/<pid>/smaps_rollup` and `fdinfo` require root**: `kwin_wayland` sets non-dumpable proc permissions (`PermissionError` when unprivileged). The Linux suite degrades cleanly (`needs_root` in `coverage.json`) and still captures `kwin_wayland` CPU (`/proc/<pid>/stat`) and RSS (`/proc/<pid>/status`).
3. **`intel_gpu_top`**: Requires installation (`igt-gpu-tools`) and either root or `kernel.perf_event_paranoid <= 1`. Unprivileged DRM `fdinfo` + `sysfs` RC6/frequency provide per-process engine `%` and GPU frequency without root.
4. **Fedora system FFmpeg codecs**: Stock Fedora `libavcodec` strips patent-encumbered native `h264`/`hevc` decoders (shipping `libopenh264` software decode only, plus native `vp9`/`av1` with VAAPI). Full H.264/HEVC VAAPI benchmarking on Fedora requires building with `--features nativis-plugin-video/vaapi`.
5. **KDE Wayland S3 occlusion**: `nativis-platform/kde-wayland` only pauses on `org.freedesktop.ScreenSaver` `ActiveChanged`, not when covered by a fullscreen window (unlike `kde-x11` or Windows `Throttler`). S3 quantifies that exact unpaused cost.
