# Nativis Evidence Suite v2 — Engineering & Verification Report

**Branch:** `feat/evidence-suite-v2` (branched from `origin/main` `651e87f`)
**Evidence Labels Used Throughout:** **PROVEN** (executed on this Linux host, verbatim output shown) | **TRACED** (exact `file:line` inspected) | **DOC** (official FFmpeg 9.1 / Microsoft docs) | **INFERRED** | **UNVERIFIED** (Windows runtime / Win32 API paths not executable on Linux).

---

## Owner Quick-Start Commands

### Windows 11 (PowerShell 5.1, interactive shell — do NOT use `powershell -File` with comma lists)

Run from the repository root (or adjust `.\scripts\` if copied into the same folder as `nativis.exe`):

```powershell
Set-ExecutionPolicy -Scope Process Bypass -Force
& .\scripts\win-suite.ps1 -NativisExe .\nativis.exe -PreflightOnly            # ~1 min, run FIRST
& .\scripts\win-suite.ps1 -NativisExe .\nativis.exe -Profile quick            # ~8 min
& .\scripts\win-suite.ps1 -NativisExe .\nativis.exe -Profile full -ClipsDir .\clips -DryRun   # shows plan + computed total time
& .\scripts\win-suite.ps1 -NativisExe .\nativis.exe -Profile full -ClipsDir .\clips            # the one real run
# after an interruption:
& .\scripts\win-suite.ps1 -NativisExe .\nativis.exe -Profile full -ClipsDir .\clips -Resume .\evidence-<stamp>
```

Optional flags: `-PresentMon C:\path\PresentMon.exe`, `-IncludeDisplayOff`, `-Battery`, `-Etl` (elevated), `-TaskManagerCheck`, `-Reference`, `-NoRedact`.

### Linux (Fedora KDE Wayland)

```bash
./scripts/make-test-clips.sh --src ./video4k.mp4 --out ./clips                # run once; copy clips/ + clips-manifest.json to Windows
./scripts/linux-suite.sh --preflight-only                                      # ~1 min, run FIRST
./scripts/linux-suite.sh --profile quick --clips-dir ./clips                   # ~4 min
./scripts/linux-suite.sh --profile full --clips-dir ./clips --dry-run          # shows plan + computed total time
./scripts/linux-suite.sh --profile full --clips-dir ./clips                    # full suite
./scripts/linux-suite.sh --profile full --clips-dir ./clips --resume ./evidence-linux-<stamp>
```

---

## 1. Root Causes Reproduced from Section 0.3

1. **`PrivateWorkingSetSize == 0` in `EX2` (**TRACED** `nativis-platform/windows/src/sink.rs`, **DOC** WinSDK / Microsoft Learn):**
   - `windows-0.62.2` / `windows-sys-0.61.2` `PROCESS_MEMORY_COUNTERS_EX2` matches the x64 96-byte WinSDK layout (`cb = 96`, `PrivateWorkingSetSize` at offset 80). Microsoft Learn documents `PROCESS_MEMORY_COUNTERS_EX2` as introduced in **Windows 10/11 22H2 Sept 2023 CU (Build `22621.2361+`)**. On pre-Sept-2023 `22621` builds, `K32GetProcessMemoryInfo` succeeds filling only `EX` (80 bytes) while leaving `PrivateWorkingSetSize == 0`.
   - **Fix:** `win-suite.ps1` measures PWS via **two independent methods** (`QueryWorkingSetEx` page walk counting `Valid (bit 0) == 1 && ShareCount (bits 1..3) == 0`, plus explicit PDH `\Process V2(<image>:<pid>)\Working Set - Private`) and flags `>2%` divergence. In-app `sink.rs` logs one `tracing::info!` notice and emits an empty CSV field instead of `0`.

2. **GPU Counter Contradictions (**TRACED** `scripts/win-evidence.ps1:817-821`):**
   - Legacy `win-evidence.ps1` passed wildcard paths (`\GPU Process Memory(pid_*...)`, `\GPU Adapter Memory(*)`) to a single PDH counter handle and read one formatted scalar, silently aggregating/corrupting across Intel UHD + RTX 4050 LUIDs.
   - **Fix:** `win-suite.ps1` enumerates instances via `PdhEnumObjectItemsW` and adds explicit non-wildcard instance paths per `(pid, luid, phys, eng, engtype)`, recording long-format CSVs (`gpu-engine.csv`, `gpu-proc-mem.csv`, `gpu-adapter-mem.csv`).

3. **`NATIVIS_FRAME_TRACE` Truncation & Detached Writer Thread (**TRACED** `src/main.rs:62`, `nativis-core/core/src/frame_trace.rs:321`):**
   - Calling `frame_trace::init_from_env()` unconditionally in `main()` before CLI dispatch caused `status`, `stop`, `pause`, `resume`, and IPC hand-offs to execute `File::create(path)`, truncating the live daemon's active trace file.
   - Also `FrameTraceHandle._writer_thread` was dropped without joining (`flush_and_shutdown()` only flushed/disconnected without waiting for I/O completion), and `frame_trace.rs` checked `NATIVIS_GIT_SHA` while `nativis-core/core/build.rs` sets `NATIVIS_GIT_COMMIT`.
   - **Fix (`PROVEN`):** Moved `init_from_env()` strictly inside `run_daemon()` and `run_decode_worker()`; added `TraceRing::send_shutdown()` and `JoinHandle::join()` in `flush_and_shutdown()`; added `--version` / `-V` / `version`; verified with `tests/cli_trace_safety.rs` and Linux preflight (`status_no_truncate=(701->701)`).

---

## 2. In-App Changes (§8.1–§8.5, Zero Default Behaviour Change)

All trace additions gate on the existing lock-free `AtomicBool` (`TRACE_ENABLED`, `Ordering::Relaxed` / zero cost when `NATIVIS_FRAME_TRACE` is unset) and obey `AGENTS.md` / `DECISIONS.md` D1–D4 (plain integers/strings across core/plugin boundaries; Windows D3D11/DXGI types confined to `nativis-platform/windows`).

| Item | Change & Location | Status | Zero-Cost When Disabled |
|---|---|---|---|
| **§8.1** | Trace init restricted to `run_daemon()` / `run_decode_worker()`; `flush_and_shutdown()` joins writer thread (`src/main.rs`, `nativis-core/core/src/frame_trace.rs`, `tests/cli_trace_safety.rs`) | **PROVEN** (Rust tests + Linux preflight) | No init / no thread spawned |
| **§8.2a** | `# throttler event=pause\|resume reason=... t=...` and `# first_present_after_resume t=...` (`windows/src/throttler.rs`, `windows/src/sink.rs`, `kde-wayland/platform/src/lib.rs`) | **PROVEN** (KDE ScreenSaver test & Rust tests); **UNVERIFIED** (Win32 Throttler runtime) | Gated by `is_enabled()` |
| **§8.2b** | `# present_stats t=.. monitor=.. calls=.. new=.. repeat=.. block_us_p50=.. block_us_p99=.. sync_interval=..` (`windows/src/d3d11_renderer.rs`, `transport-shm/src/lib.rs`) | **PROVEN** on Linux (`64` rows in 60s S3 run); **UNVERIFIED** on Windows DXGI | Single `is_enabled()` branch per present |
| **§8.2c** | `# dxgi_adapter ... luid=0x...` (`windows/src/d3d11_renderer.rs`) | **TRACED**; **UNVERIFIED** on Windows | Only runs once when trace enabled |
| **§8.2d** | Extended `# stream_meta` (`codec_name`, `profile`, `level`, `bit_depth`, `fps`, `bitrate`, `color_range`, `color_space`, `has_b_frames`, `refs`, `decoder_initial_pool_size`, `extra_hw_frames`, `device_model`) + `# stream_counters` (`decoder_errors`, `frames_dropped`, `frames_skipped`, `get_format_fallbacks`, `max_simultaneous_slices_in_flight`) (`plugins/video_backend/src/lib.rs`) | **PROVEN** on Linux (`vp9_4k30`: `decoder_initial_pool_size=0 extra_hw_frames=-1 max_simultaneous_slices_in_flight=1`) | Atomic increments + `is_enabled()` check |
| **§8.3** | Once-logged `PrivateWorkingSetSize == 0` diagnostic notice + empty trace column (`windows/src/sink.rs`) | **TRACED**; **UNVERIFIED** on Windows | Normal `sink.rs` sampling path |
| **§8.4** | Diagnostic opt-in `NATIVIS_EXPERIMENT_HW_POOL_SIZE=<n>` + `NATIVIS_EXPERIMENT_UNSAFE=1` (`plugins/video_backend/src/lib.rs`) | **PROVEN** unit test (`test_experiment_hw_pool_size_parsing_and_safety_gate`); **UNVERIFIED** on Windows D3D11VA | Unset -> exact default FFmpeg pool path |
| **§8.5** | CLI `--version` / `-V` / `version` without touching config or trace (`src/main.rs`) | **PROVEN** (`nativis 0.1.0 (6932c99)`) | CLI exit only |

---

## 3. M5 Investigation — FFmpeg 9.1 `initial_pool_size` (D3D11VA) (**DOC**)

Inspected FFmpeg `release/9.1` (`libavcodec/dxva2.c:658-696` and `libavcodec/decode.c:1106-1197`) as pinned by CI (`autobuild-2026-12-15-12-47`):

1. **Where `20` (readback) and `23` (zero-copy) come from (**DOC**):**
   - `ff_dxva2_common_frame_params` (`dxva2.c:658-682`) computes surface count: `1` base surface + `16` for H.264/HEVC DPB refs = **`17`** (VP9/AV1 adds `8`).
   - `ff_decode_get_hw_frames_ctx` (`decode.c:1132-1136`) guarantees a minimum of 4 working surfaces by adding **`+3`** (`17 + 3 = 20`).
   - `avcodec_get_hw_frames_parameters` (`decode.c:1191-1197`) adds `avctx->extra_hw_frames`: **`+0`** in readback mode (= **`20`**) and **`+3`** (`extra_hw_frames = 3` set in `plugins/video_backend/src/lib.rs`) in zero-copy mode (= **`23`**). (Nativis disables frame threading on HW decode, so `FF_THREAD_FRAME` contributes `0`.)
2. **Whether overriding `hw_frames_ctx->initial_pool_size` inside `get_format` is supported (**DOC**):**
   - **Yes.** `decode.c:1106` explicitly returns early (`if (avctx->hw_frames_ctx) return 0;`) when the caller pre-allocates `avctx->hw_frames_ctx` via `avcodec_get_hw_frames_parameters`, sets `AVHWFramesContext.initial_pool_size`, and calls `av_hwframe_ctx_init` inside `get_format`. Furthermore, `dxva2.c:696` in FFmpeg 9.1 includes `D3D11_BIND_SHADER_RESOURCE` cleanly.
   - This supports `NATIVIS_EXPERIMENT_HW_POOL_SIZE=<n>` for both readback and zero-copy in S8. `NATIVIS_EXPERIMENT_UNSAFE=1` is required below the stream's safe DPB threshold so unsafe pool reduction cannot happen accidentally.

---

## 4. Verification Summary

### 4.1 Rust Workspace CI Checks (**PROVEN** after final `.rs` commit `dd3cf99` and re-verified on `bdda452`)

- `cargo fmt --check`: **PASS** (exit 0)
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS** (exit 0, 0 warnings)
- `cargo test --workspace`: **PASS** across all crates (`cli_trace_safety` 1 passed, `nativis_core` 9 passed, `nativis_plugin_video` 22 passed, `nativis_runtime` 5 passed, `nativis_transport_shm` 4 passed, `nativis_platform_kde` 4 passed, `nativis_platform_kde_wayland` 5 passed, `nativis_platform_wayland` 2 passed, `nativis_platform_windows` 4 passed, `nativis_plugin_image` 4 passed, `nativis_ipc` 4 passed, `nativis_bootstrapper` 2 passed, `nativis_event` 1 passed, `nativis_v1_core` 16 passed / 1 ignored manual stress, `nativis_v2_core` 16 passed / 1 ignored manual stress)
- `cargo check --target x86_64-pc-windows-gnu -p nativis --no-default-features`: **PASS** (exit 0)

### 4.2 PowerShell 5.1 Gate, SelfTest & Simulate (**PROVEN** via `pwsh 7.7.1` + `PSScriptAnalyzer 1.25.0` after final `.ps1` edit)

- **PS7-only & ASCII grep check** (`scripts/win-suite.ps1`, `scripts/win-suite-analyze.ps1`): `non_ascii=0, findings=0`, `ternary hits: 0`
- **AST Parser + Compatibility Gate:**
```text
PARSE scripts/win-suite.ps1: errors=0
COMPAT_GATE scripts/win-suite.ps1: findings=0
PARSE scripts/win-suite-analyze.ps1: errors=0
COMPAT_GATE scripts/win-suite-analyze.ps1: findings=0
```
  (Checked with `PSUseCompatibleSyntax` `TargetVersions @('5.1')` and `PSUseCompatibleCommands` profile `win-8_x64_10.0.14393.0_5.1.14393.2791_x64_4.0.30319.42000_framework`. Also checked `-PreflightOnly`, `-DryRun`, `-Profile quick -Simulate`, `-Resume`: all passed; note the `-SelfTest` full run ran against 27 synthetic fixtures -> 24 valid / 1 invalid / 2 extra S8/S2b, confirming 60.0 MiB/hr OLS slope, `candidate_best`, GPU counter mismatch `WARN`, and all 14 markdown sections.)
- **`-SelfTest` output:**
```text
=== Nativis win-suite.ps1 SelfTest ===
  Profile quick: 6 runs, est 5.2 min
  Profile standard: 56 runs, est 62.4 min
  Profile full: 64 runs, est 109.6 min
=== Nativis win-suite-analyze.ps1 SelfTest (>= 24 synthetic runs) ===
  Verified 24 synthetic runs, slope=60 MiB/hr, candidate_best=PASS, GPU mismatch flag=PASS, 14 sections=PASS
SelfTest PASS
SelfTest PASS
EXIT=0
```
- **`-DryRun -Profile full -ClipsDir .../clips_v2 -Simulate` computed budget:**
  `TOTAL : 116 run(s) ~ 165.9 min (2.77 h)` (`S0: 1`, `S1: 4`, `S2a: 24`, `S2b: 54`, `S3: 6`, `S4: 8`, `S5: 6`, `S6: 2`, `S7: 1`, `S8: 10`).

### 4.3 Test Clip Generation (`scripts/make-test-clips.sh`) (**PROVEN**)

Generated all **8** variants (`skipped: []`) into scratch (`clips-manifest.json`):
`h264_4k30.mp4`, `h264_1080p30.mp4`, `h264_1080p60.mp4`, `hevc_4k30_8bit.mp4`, `hevc_4k30_10bit.mp4`, `hevc_1080p60_10bit.mp4`, `vp9_4k30.mp4`, `av1_4k30.mp4`.
(Distro `/usr/bin/ffmpeg` lacked the proprietary HEVC decoder for `video4k.mp4`, so `make-test-clips.sh` logged and fell back cleanly to real 4K60 `ronova.mp4` as source.)

### 4.4 Real Linux Suite Execution (`scripts/linux-suite.sh` + `scripts/linux-suite-analyze.py`) (**PROVEN** on Fedora 44 KDE Wayland, Intel Raptor Lake-P `i915` `0xa7a8`)

- `bash -n scripts/linux-suite.sh`: **PASS**; `python3 -m py_compile scripts/linux-suite-analyze.py` + `--self-test`: **PASS** (`s6_slope=36.01 MiB/hr`). Note: `shellcheck` is `counter_unavailable` on this host (`shellcheck not installed in PATH`; Fedora mirror timed out during package probe).
- **`--preflight-only` real output:**
```text
Host: NAME="Fedora Linux" VERSION="44 (Forty Four)" | kernel 7.2.10-200.fc44.x86_64 | desktop KDE (wayland)
Binary: nativis 0.1.0 (6932c99) | linkage=system-dynamic | VAAPI strings=yes
Power: AC | profile=performance | perf_event_paranoid=2
Smoke test (5s CuteBunny.jpg): alive=True handoff=False status_no_truncate=(701->701) trace_final_bytes=701 present_stats_rows=0

Metric                              Status               Detail
------------------------------------------------------------------------------------------
M1_cpu_nativis_proc_stat            captured             /proc/<pid>/stat
M1_cpu_plasmashell_proc_stat        captured             /proc/6211/stat
M1_cpu_kwin_proc_stat               captured             /proc/5752/stat
M2_ram_nativis_smaps_rollup         captured             /proc/<pid>/smaps_rollup (Pss/Rss/Private_Dirty)
M2_ram_plasmashell_smaps_rollup     captured             /proc/6211/smaps_rollup
M2_ram_kwin_smaps_rollup            needs_root           PermissionError reading /proc/5752/smaps_rollup
M2_ram_kwin_status_rss              captured             /proc/5752/status
M2_ram_system_meminfo               captured             /proc/meminfo
M2_shm_dev_shm                      captured             /dev/shm/nativis*
M3_gpu_nativis_fdinfo               captured             /proc/<pid>/fdinfo/* (VAAPI active runs)
M3_gpu_plasmashell_fdinfo           captured             /proc/6211/fdinfo
M3_gpu_kwin_fdinfo                  needs_root           PermissionError opening /proc/5752/fdinfo
M3_gpu_intel_gpu_top                counter_unavailable  intel_gpu_top not installed (perf_event_paranoid=2)
M3_gpu_sysfs_rc6                    captured             sysfs gt0/rc6_residency_ms
M3_gpu_sysfs_freq                   captured             sysfs gt0/rps_act_freq_mhz
M4_present_stats_shm_trace          captured             NATIVIS_FRAME_TRACE (# present_stats)
M5_decoder_stream_meta_trace        captured             NATIVIS_FRAME_TRACE (# stream_meta & # stream_counters)
tool_shellcheck                     counter_unavailable  shellcheck not installed in PATH

PREFLIGHT RESULT: PASS (ready for quick/standard/full run)
```

- **`--profile quick` real output (`vp9_4k30`, 6/6 valid):**
  - `vaapi+gpu@1920x1080` (`candidate_best`): CPU **`0.62%`**, PSS **`93.4 MiB`**, RSS **`120.4 MiB`**, GPU **`20.6%` (`video`)**, GPU Res **`82.8 MiB`**, `plasmashell` Render GPU **`7.8%`**, `/dev/shm` **`7.91 MiB`**, **`30.10 fps`**, present interval p99 **`33.86 ms`**, sampler overhead **`0.12%`**.
  - `vaapi+off@1920x1080` (dominated): CPU **`4.37%`**, PSS **`132.0 MiB`**, GPU **`20.6%` (`video`)**, `plasmashell` Render GPU **`14.3%`** (nearly 2x compositor GPU load without downscale), `/dev/shm` **`11.87 MiB`**, **`30.13 fps`**.
  - `software+off@1920x1080`: CPU **`4.87%`**, PSS **`223.2 MiB`**, `plasmashell` Render GPU **`13.5%`**, **`30.15 fps`**.
  - Noise attribution caught background process (`NOISY: ZenlessZoneZero (17.03%)`) cleanly.

- **`--profile standard` slice (`S0, S2b, S3, S4` on `vp9_4k30` + `av1_4k30`, 12 runs -> 8 valid / 4 excluded):**
  - **Self-validation / Excluded runs:** All 4 `av1_4k30 + vaapi` runs failed HW decoder open because Raptor Lake-P lacks AV1 HW decode and were cleanly quarantined (`invalid_reason="missing_decode_mode_in_log;empty_trace_frames"`), while `av1_4k30 + software` completed cleanly at `9.12%` CPU, `322.2 MiB` PSS, `30.16 fps`.
  - **S3 KDE Wayland Occlusion finding (`012_S3_r1_occluded_fullscreen_vaapi_gpu`):** `pause_observed=False`, `present_stats_rows=64` (`1951` presents in `60s` = `29.98 fps`), Pre-visible CPU `0.44%` -> Fullscreen occluded CPU `0.19%` -> Post-visible CPU `0.38%`, PSS `46.2 -> 45.8 -> 46.1 MiB`. This proves empirically that `kde-wayland` does **not** pause playback under fullscreen window occlusion (only on `org.freedesktop.ScreenSaver`).

- **Validity metadata example (`012_S3_r1_occluded_fullscreen_vaapi_gpu/run-meta.json` excerpt):**
  `steady_actual_s: 61.26` (vs `duration_s: 60`), `daemon_handoff: false`, `hung: false`, `trace_rows: 1981`, `present_stats_rows: 64`, `observed_modes: ["vaapi", "vaapi+cpu_readback"]`, `valid: true`.

---

## 5. UNVERIFIED Windows Functions & Exact `-PreflightOnly` Failure Signatures

Every Windows Win32/PDH/WMI/D3D11 call cannot run on Linux and is marked **UNVERIFIED**. Run `& .\scripts\win-suite.ps1 -NativisExe .\nativis.exe -PreflightOnly` first (~1 min). Below is what each failure looks like so any issue can be diagnosed from that 1-minute output:

| UNVERIFIED Component / Function | Exercised In | Failure Signature in `-PreflightOnly` Output | Action / Likely 1-Line Cause |
|---|---|---|---|
| `NativisWinProbe2` C# `Add-Type` compilation (`kernel32`/`psapi`/`pdh`/`dwmapi`/`user32` P/Invoke) | `win-suite.ps1` startup | `[FAIL] CSharpProbe : <C# compiler error>` | Send exact `csc` error line; likely missing type import on older PS 5.1 `.NET` target |
| `PdhEnumObjectItemsW` (`GPU Engine`, `GPU Process Memory`, `GPU Adapter Memory`, `Process V2`) | `Invoke-ProbeEnumInstances` | `[WARN] Counter:<Name> : 0 instances enumerated` | Counter set missing or localized PerfMon name mismatch (`PdhEnumObjectItemsW` uses English registry names) |
| `PdhSampler.AddEnglish` (`Processor Information`, `Memory`) | `Invoke-Preflight` | `[WARN] Counter:<Name> : English PDH missing: \<path>` | Rebuild PerfMon counters (`lodctr /r`) or non-English PDH table issue |
| `QueryWorkingSetEx` page walk (`ShareCount == 0` private WS) + `GetProcessMemoryInfo(EX2)` | `Invoke-ProbeReadProcMetrics` | `[WARN] QueryWorkingSetEx : QueryWorkingSetEx returned 0 or failed` (`pws_qws_walk=failed(qws_zero)`) | Process token/buffer struct layout issue in `PSAPI_WORKING_SET_EX_INFORMATION` (`cb`/pointer alignment) |
| `DwmGetCompositionTimingInfo` + `EnumDisplaySettingsExW` | `Get-DwmTimingSnapshot` / `Get-MonitorDetails` | `[WARN] DwmGetCompositionTimingInfo : DWM timing unavailable` | DWM desktop composition disabled or headless/RDP session |
| `Win32_Process.ParentProcessId` + `CreateToolhelp32Snapshot` tree PID tracking | `Invoke-ProbeGetTreePids` / `Stop-NativisDaemon` | `[FAIL] NativisExe:CleanStart : <N> leftover nativis processes could not be stopped` | Stale elevated daemon or bootstrapper child process requiring `taskkill /T /F` |
| `win-suite.ps1` launch + `--version` + trace no-truncate check + `nativis stop` graceful flush | `Invoke-Preflight` `LaunchTest` | `[FAIL] NativisExe:LaunchTest : ...` (IPC handoff, trace empty, or stop timeout) | Leftover daemon wasn't stopped, wrong exe path, or `NATIVIS_FRAME_TRACE` path unwritable |
| `BatteryStatus` WMI (`-Battery` only) | `Invoke-Preflight` | `[WARN] BatteryWMI : BatteryStatus WMI unavailable` | Running on AC desktop or firmware does not expose `root\wmi BatteryStatus` |
| `PresentMon` / `wpr.exe` ETW (opt-in only) | `Invoke-Preflight` | `[WARN] PresentMon : <path>` or `[WARN] WprEtl : admin=False ...` | Binary path invalid or shell is not elevated (`Run as Administrator` only if `-Etl` requested) |
| Windows D3D11 `# throttler`, `# first_present_after_resume`, `# dxgi_adapter luid=`, `# present_stats`, `NATIVIS_EXPERIMENT_HW_POOL_SIZE` | `nativis-platform/windows`, `video_backend` | Verified on real Windows run (`S3`, `S8`, `S2a`) | Send `run-meta.json` + `app-stdout.log` + `trace-frames.csv` header/comments |

---

## 6. Real Windows 11 Full-Profile Hardware Results & Root-Cause Conclusions (`PROVEN`)

The maintainer ran `win-suite.ps1 -Profile full` on the dual-GPU Windows 11 host (`i7-13620H` 16 logical CPUs, 16 GB RAM, Win11 `< 22621.2361`, Intel UHD `0x103f6` + NVIDIA RTX 4050 Laptop `0x107c5`, High Performance plan, HAGS `HwSchMode=2`). Uploaded bundle (`media_1797661570112_365cb848.zip`, **110 runs**) was extracted to scratch and re-analyzed offline via `win-suite-analyze.ps1` (`102 valid / 8 excluded`).

### 6.1 Suite / Analyzer Bugs Caught & Fixed
1. **`win-suite-analyze.ps1` process-tree & CPU averaging:** `sampler.csv` logs two `nativis*` PIDs per timestamp (`nativis` bootstrapper/parent + `nativis_child` worker). Aggregating per-tick across the tree and using mean for discrete 15.625 ms `GetProcessTimes` `cpu_pct` eliminated half-value PWS/Commit splits and `0.00%` median CPU artifacts.
2. **`win-suite-analyze.ps1` GPU PID filtering & UMA cross-check:** `gpu-engine.csv` and `gpu-proc-mem.csv` now filter strictly to `$natPidSet` (excluding `dwm.exe` / `explorer.exe`), and Section 14 compares total DXGI `(Local + NonLocal)` vs target-LUID PDH `(Dedicated + Shared)` so Intel UMA adapters (DXGI `Local` vs WDDM PDH `Shared`) pass accurately (**98/99 valid video runs PASS**, only 1 AV1 outlier `WARN`).
3. **`win-suite.ps1` `DWM_TIMING_INFO` + `DEVMODEW` + `Get-MonitorDetails`:** Added `Pack = 1` on `DWM_TIMING_INFO` (292 bytes) and the 8 trailing `uint` fields on `DEVMODEW` (220 bytes), plus `@()` / Screen fallback in `Get-MonitorDetails` (fixing `monitors: null`, `dwm_timing.ok: false`, and the StrictMode `$mons.Count` crash in `run-078/079`).
4. **`win-suite.ps1` S1 silence & S3 occlusion:** Exempted `S1` (`static_image`) from `MaxSilenceSec` hang detection, pumped `Application::DoEvents()` continuously while the S3 occlusion `Form` is visible (setting `Bounds` after `Show()`), and restricted `expected_pause_event_missing` to `virtual_screen` and `display_off` (`primary_only` and `minimize_all` are unpaused multi-monitor / desktop-visible controls per `throttler.rs:238-246`).
5. **PS 5.1 Gate After Fixes (`PROVEN`):** `Parser::ParseFile` PASS (4 `.ps1` files), `Invoke-ScriptAnalyzer` (`PSUseCompatibleSyntax` 5.1 + `PSUseCompatibleCommands`) = **0 findings**, `win-suite.ps1 -SelfTest` = `SelfTest PASS`, `win-suite-analyze.ps1 -SelfTest` = `SelfTest PASS` (`24` runs, `slope=60 MiB/hr`), pure ASCII = OK.

### 6.2 Key Hardware Measurements (`win_result_reanalyzed`)

- **S0 Idle Baseline:** Sys Avail `10,312.0 MiB`, DWM CPU `0.01%`.
- **S1 Static Image (`CuteBunny.jpg`, recovered from `results.csv`):**
  - `minimum_power`: CPU `0.00%–0.01%` (`~1.0M cycles/s`), PWS `53.2–53.3 MiB`, Commit `143.5–143.6 MiB`, GPU `0.0%` (`0 Ded / 47.8 Shr MiB`), SysRAM Delta `6–7 MiB`.
  - `high_performance`: CPU `0.00%–0.02%` (`~2.6M–2.9M cycles/s`), PWS `59.0–59.2 MiB`, Commit `237.7–239.7 MiB`, GPU `0.0%` (`29.0 Ded / 44.7 Shr MiB`), SysRAM Delta `0–3 MiB`.
- **S2a Main Matrix (`h264_4k30`, N=3, medians):**
  - `zc1 + ds-off + high_performance` (`candidate_best` on RTX 4050): CPU **`0.07%`** (`394M cycles/s`), PWS **`96.8 MiB`**, Commit `594.6 MiB`, GPU `12.6% VideoDecode` (`332 Ded / 71 Shr MiB`), SysRAM Delta `-27.0 MiB`, **`30.1 fps`**, present `p99 = 35.3–36.8 ms`.
  - `zc0 + ds-gpu + high_performance` (`fallback_rung_2`): CPU **`0.13%`** (`924M cycles/s`), PWS `150.4 MiB`, Commit `618–620 MiB`, GPU `12.5% VideoDecode` (`309 Ded / 107 Shr`), SysRAM Delta `31.0 MiB`, **`30.1 fps`**, `p99 = 35.0–35.1 ms`.
  - `zc0 + ds-gpu + minimum_power`: CPU `0.23%` (`680M cycles/s`, -35% vs `ds-off`), PWS `151.9 MiB`, Commit `559.9 MiB`, SysRAM Delta `42.0 MiB`, GPU `16.2% VideoDecode` (`273 Ded / 97 Shr`), **`30.0 fps`**, `p99 = 48.1–48.3 ms`.
  - `zc0 + ds-off + minimum_power`: CPU `0.37%` (`1,049M cycles/s`), PWS `229.6 MiB`, Commit `629.8 MiB`, SysRAM Delta `114.0 MiB`, `p99 = 48.0–48.2 ms`.
  - `zc1 + ds-off + minimum_power`: CPU `0.11%` (`111M cycles/s`), PWS **`431.5 MiB`**, Commit `532.3–532.4 MiB`, GPU **`50.1% VideoDecode` (`0 Ded / 398 Shr MiB`)**, SysRAM Delta **`323.0 MiB`**, `p99 = 48.1–50.3 ms`.

### 6.3 Actionable Root-Cause Insights
1. **Hybrid-GPU Leakage in `readback` Mode (`PROVEN`):** Even under `-gpu_pref minimum_power` (Intel UHD `0x103f6` renderer), `d3d11va+cpu_readback` (`run-027`) opens FFmpeg's default `av_hwdevice_ctx_create` on Adapter 0 (**RTX 4050 `0x107c5`**), consuming **`272.55 MiB Dedicated` + `52.49 MiB Shared`** and **`15.75% VideoDecode`** on the dGPU, while Intel UHD takes `44.98 MiB Shared` + `5.01% 3D`.
2. **60 FPS Bottleneck / `31.6 fps` Ceiling (`PROVEN`):** Every 60 fps clip (`h264_1080p60`, `hevc_1080p60_10bit`, both `zc0` and `zc1`) capped at **`31.6–31.7 fps`** (`497–719` frames skipped, `1696–1730` present intervals `>1.5x`, `repeat_ratio = 0.000`), identifying an effective `~31.6 ms` pacing ceiling in the Windows present/conductor path.
3. **`S8` Pool Sweep (`20 -> 5` Slices, `PROVEN`):** Lowering `NATIVIS_EXPERIMENT_HW_POOL_SIZE` from `20 -> 12 -> 8 -> 6 -> 5` cut `pool_mib` linearly from `237.3 -> 142.4 -> 94.9 -> 71.2 -> 59.3 MiB` and Commit from `561.3 -> 382.4 MiB` (**-178.9 MiB**) with **`0` decoder errors**, `5` slices used (`max_in_flight = 1`), and **`30.0–30.1 fps`** throughout.
4. **Long-Run Stability (`S6`, `1200 s`, `PROVEN`):** Linear-fit slopes were `+2.42 MiB/hr` Commit and `+2.86 MiB/hr` PWS for `long_best` (`+4.52` / `+5.79 MiB/hr` for `long_default`), with negative handle/thread slopes (`-18.4 / -12.8 per hr`).

