#!/usr/bin/env bash
set -euo pipefail

# Nativis Linux Evidence Suite (Fedora KDE Wayland + Intel iGPU / VAAPI)
# Measures: nativis daemon/tree, plasmashell, kwin_wayland, sampler, DRM fdinfo,
# /dev/shm, /proc/meminfo system delta, and NATIVIS_FRAME_TRACE cadence/decoder counters.
#
# Reuses design patterns from scripts/bench-downscale.sh & plugins/video_backend/examples/downscale_bench.rs
# (interleaved randomized round ordering, warmup/steady/cooldown, mode/downscale verification)
# while staying platform-isolated from scripts/win-suite.ps1 (DECISIONS.md D4).

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ANALYZER_PY="${ROOT_DIR}/scripts/linux-suite-analyze.py"

PROFILE="quick"
BIN_PATH=""
VAAPI_BIN_PATH=""
CLIPS_DIR=""
CLIPS_CSV=""
STATIC_IMAGE=""
SCENARIOS_CSV=""
REPEATS=""
WARMUP_SEC=10
DURATION_SEC=45
COOLDOWN_SEC=10
LONG_MINUTES=20
SAMPLE_INTERVAL_MS=500
MAX_SILENCE_SEC=60
NOISY_CPU_PCT="15.0"
TARGET_RES="1920x1080"
SEED=42
OUT_DIR=""
RESUME_DIR=""
INCLUDE_TOPOLOGY=""
PREFLIGHT_ONLY=0
DRY_RUN=0
NO_REDACT=0
VERBOSE=0

usage() {
    cat <<'EOF'
Usage: ./scripts/linux-suite.sh [options]

Options:
  --profile <quick|standard|full>  Run profile (default: quick)
  --bin <path>                     Path to nativis binary (auto-detected if omitted)
  --vaapi-bin <path>               Optional VAAPI-built binary (defaults to --bin)
  --clips-dir <dir>                Directory containing clips-manifest.json
  --clips <csv>                    Comma/semicolon separated extra/override clip paths
  --static-image <path>            Static image for S1/preflight (default: assets/samples/nativis-sample.png)
  --scenarios <csv>                Subset of scenarios (S0,S1,S2a,S2b,S3,S4,S6,S7)
  --repeats <N>                    Override repeat count per cell
  --warmup <sec>                   Warmup duration in seconds (default: 10)
  --duration <sec>                 Steady-state duration in seconds (default: 45)
  --cooldown <sec>                 Cooldown seconds between runs (default: 10)
  --long-minutes <min>             Duration per S6 long run in minutes (default: 20)
  --sample-interval-ms <ms>        Sampler polling interval (default: 500)
  --max-silence-sec <sec>          Hang timeout if stdout/trace silent (default: 60)
  --noisy-cpu-pct <float>          Other-process CPU % threshold for noisy flag (default: 15.0)
  --target-res <WxH>               Target downscale resolution (default: 1920x1080)
  --seed <int>                     PRNG seed for randomized run order (default: 42)
  --out-dir <dir>                  Output directory (default: evidence-linux-<utc>)
  --resume <dir>                   Resume interrupted suite from existing evidence dir
  --include-topology               Enable S7 monitor hotplug (kscreen-doctor; default ON in full)
  --preflight-only                 Verify counters, tools, and 5s launch/trace smoke test (~1 min)
  --dry-run                        Print scenario plan and computed time budget without running
  --no-redact                      Do not redact username/home paths in output archive
  --verbose                        Verbose logging
  -h, --help                       Show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --profile) PROFILE="$2"; shift 2 ;;
        --bin) BIN_PATH="$2"; shift 2 ;;
        --vaapi-bin) VAAPI_BIN_PATH="$2"; shift 2 ;;
        --clips-dir) CLIPS_DIR="$2"; shift 2 ;;
        --clips) CLIPS_CSV="$2"; shift 2 ;;
        --static-image) STATIC_IMAGE="$2"; shift 2 ;;
        --scenarios) SCENARIOS_CSV="$2"; shift 2 ;;
        --repeats) REPEATS="$2"; shift 2 ;;
        --warmup) WARMUP_SEC="$2"; shift 2 ;;
        --duration) DURATION_SEC="$2"; shift 2 ;;
        --cooldown) COOLDOWN_SEC="$2"; shift 2 ;;
        --long-minutes) LONG_MINUTES="$2"; shift 2 ;;
        --sample-interval-ms) SAMPLE_INTERVAL_MS="$2"; shift 2 ;;
        --max-silence-sec) MAX_SILENCE_SEC="$2"; shift 2 ;;
        --noisy-cpu-pct) NOISY_CPU_PCT="$2"; shift 2 ;;
        --target-res) TARGET_RES="$2"; shift 2 ;;
        --seed) SEED="$2"; shift 2 ;;
        --out-dir) OUT_DIR="$2"; shift 2 ;;
        --resume) RESUME_DIR="$2"; shift 2 ;;
        --include-topology) INCLUDE_TOPOLOGY="1"; shift ;;
        --preflight-only) PREFLIGHT_ONLY=1; shift ;;
        --dry-run) DRY_RUN=1; shift ;;
        --no-redact) NO_REDACT=1; shift ;;
        --verbose) VERBOSE=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
    esac
done

case "$PROFILE" in
    quick|standard|full) ;;
    *) echo "Invalid --profile '$PROFILE' (expected quick|standard|full)" >&2; exit 2 ;;
esac

if [[ -z "$INCLUDE_TOPOLOGY" ]]; then
    if [[ "$PROFILE" == "full" ]]; then
        INCLUDE_TOPOLOGY="1"
    else
        INCLUDE_TOPOLOGY="0"
    fi
fi

if ! command -v python3 >/dev/null 2>&1; then
    echo "FAIL: python3 is required for Linux suite sampling and analysis." >&2
    exit 1
fi

resolve_bin() {
    local cand
    if [[ -n "$BIN_PATH" ]]; then
        if [[ -x "$BIN_PATH" ]]; then
            readlink -f "$BIN_PATH"
            return 0
        fi
        echo "Error: specified --bin not executable: $BIN_PATH" >&2
        exit 1
    fi
    for cand in \
        "${ROOT_DIR}/target/release/nativis" \
        "${ROOT_DIR}/target/debug/nativis" \
        "${ROOT_DIR}/nativis"
    do
        if [[ -x "$cand" ]]; then
            readlink -f "$cand"
            return 0
        fi
    done
    echo "Error: no nativis binary found (checked target/release/nativis, target/debug/nativis, ./nativis). Build first or pass --bin." >&2
    exit 1
}

if [[ "$DRY_RUN" -eq 0 ]]; then
    BIN_PATH="$(resolve_bin)"
else
    BIN_PATH="$(resolve_bin 2>/dev/null || echo "${ROOT_DIR}/target/release/nativis")"
fi

if [[ -n "$VAAPI_BIN_PATH" ]]; then
    if [[ ! -x "$VAAPI_BIN_PATH" ]]; then
        echo "Error: --vaapi-bin not executable: $VAAPI_BIN_PATH" >&2
        exit 1
    fi
    VAAPI_BIN_PATH="$(readlink -f "$VAAPI_BIN_PATH")"
else
    VAAPI_BIN_PATH="$BIN_PATH"
fi

if [[ -z "$STATIC_IMAGE" ]]; then
    if [[ -f "${ROOT_DIR}/assets/samples/nativis-sample.png" ]]; then
        STATIC_IMAGE="${ROOT_DIR}/assets/samples/nativis-sample.png"
    elif [[ -f "${ROOT_DIR}/nativis-sample.png" ]]; then
        STATIC_IMAGE="${ROOT_DIR}/nativis-sample.png"
    fi
fi
if [[ -n "$STATIC_IMAGE" && -f "$STATIC_IMAGE" ]]; then
    STATIC_IMAGE="$(readlink -f "$STATIC_IMAGE")"
fi

STAMP="$(date -u +%Y%m%d-%H%M%SZ)"
if [[ -n "$RESUME_DIR" ]]; then
    OUT_DIR="$(readlink -f "$RESUME_DIR")"
    if [[ ! -d "$OUT_DIR" ]]; then
        echo "Error: --resume directory does not exist: $OUT_DIR" >&2
        exit 1
    fi
elif [[ -z "$OUT_DIR" ]]; then
    OUT_DIR="${ROOT_DIR}/evidence-linux-${STAMP}"
fi
if [[ "$DRY_RUN" -eq 0 ]]; then
    mkdir -p "$OUT_DIR"
    OUT_DIR="$(readlink -f "$OUT_DIR")"
fi

CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/nativis"
CONFIG_FILE="${CONFIG_DIR}/config.json"
STATE_PROTECTED=0
CONFIG_HAD_ORIG=0
CONFIG_BACKUP_PATH=""
PREV_DAEMON_CMD=""
TOPOLOGY_SAVED=0
TOPOLOGY_OUTPUT_ARGS=""
SAMPLER_PID=""
OCCLUDE_PID=""

log_info() {
    echo "[linux-suite $(date -u +%H:%M:%S)] $*" >&2
}

log_dbg() {
    if [[ "$VERBOSE" -eq 1 ]]; then
        echo "[linux-suite DEBUG] $*" >&2
    fi
}

stop_all_nativis() {
    local sig_wait=0
    if pgrep -x nativis >/dev/null 2>&1; then
        # Always unset NATIVIS_FRAME_TRACE so IPC client does not touch active trace
        (unset NATIVIS_FRAME_TRACE NATIVIS_DECODE NATIVIS_VIDEO_DOWNSCALE NATIVIS_TARGET_RESOLUTION; "$BIN_PATH" stop >/dev/null 2>&1 || true)
        while pgrep -x nativis >/dev/null 2>&1 && [[ $sig_wait -lt 16 ]]; do
            sleep 0.5
            sig_wait=$((sig_wait + 1))
        done
        if pgrep -x nativis >/dev/null 2>&1; then
            pkill -TERM -x nativis >/dev/null 2>&1 || true
            sleep 2
        fi
        if pgrep -x nativis >/dev/null 2>&1; then
            pkill -KILL -x nativis >/dev/null 2>&1 || true
            sleep 0.5
        fi
    fi
}

cleanup() {
    local rc=$?
    set +e
    if [[ -n "$OCCLUDE_PID" ]] && kill -0 "$OCCLUDE_PID" 2>/dev/null; then
        kill -TERM "$OCCLUDE_PID" 2>/dev/null || true
    fi
    if [[ -n "$SAMPLER_PID" ]] && kill -0 "$SAMPLER_PID" 2>/dev/null; then
        kill -TERM "$SAMPLER_PID" 2>/dev/null || true
        wait "$SAMPLER_PID" 2>/dev/null || true
    fi
    if [[ "$STATE_PROTECTED" -eq 1 ]]; then
        stop_all_nativis
        if [[ "$TOPOLOGY_SAVED" -eq 1 ]] && command -v kscreen-doctor >/dev/null 2>&1; then
            if [[ -n "$TOPOLOGY_OUTPUT_ARGS" ]]; then
                # shellcheck disable=SC2086
                kscreen-doctor $TOPOLOGY_OUTPUT_ARGS >/dev/null 2>&1 || true
            fi
        fi
        mkdir -p "$CONFIG_DIR"
        if [[ "$CONFIG_HAD_ORIG" -eq 1 && -f "$CONFIG_BACKUP_PATH" ]]; then
            cp -f "$CONFIG_BACKUP_PATH" "$CONFIG_FILE"
            log_info "Restored original config: $CONFIG_FILE"
        elif [[ "$CONFIG_HAD_ORIG" -eq 0 && -f "$CONFIG_FILE" ]]; then
            rm -f "$CONFIG_FILE"
        fi
        if [[ -n "$PREV_DAEMON_CMD" ]]; then
            log_info "Restoring previously running nativis daemon..."
            (
                unset NATIVIS_FRAME_TRACE NATIVIS_DECODE NATIVIS_VIDEO_DOWNSCALE NATIVIS_TARGET_RESOLUTION
                # shellcheck disable=SC2086
                nohup $PREV_DAEMON_CMD </dev/null >/dev/null 2>&1 &
                disown 2>/dev/null || true
            )
            sleep 1
        fi
    fi
    exit "$rc"
}

backup_state_and_arm_trap() {
    if [[ "$STATE_PROTECTED" -eq 1 ]]; then
        return 0
    fi
    STATE_PROTECTED=1
    trap cleanup EXIT INT TERM

    CONFIG_BACKUP_PATH="${OUT_DIR}/config.backup.json"
    if [[ -f "$CONFIG_FILE" ]]; then
        CONFIG_HAD_ORIG=1
        cp -f "$CONFIG_FILE" "$CONFIG_BACKUP_PATH"
    fi

    # Detect running live daemon so we can stop it for clean measurements and restore it afterwards
    local prev_line=""
    prev_line="$(pgrep -a -x nativis | head -n 1 || true)"
    if [[ -n "$prev_line" ]]; then
        PREV_DAEMON_CMD="${prev_line#* }"
        python3 - "$prev_line" "${OUT_DIR}/prev-daemon.json" <<'PY'
import json, sys
line = sys.argv[1]
out = sys.argv[2]
parts = line.split(" ", 1)
with open(out, "w") as f:
    json.dump({"pid": int(parts[0]), "cmdline": parts[1] if len(parts) > 1 else ""}, f, indent=2)
PY
        log_info "Stopping pre-existing nativis daemon (will restore cleanly on exit): $PREV_DAEMON_CMD"
        stop_all_nativis
    fi
    mkdir -p "$CONFIG_DIR"
}

# Build execution plan in Python cleanly so DryRun and real execution share identical math & randomization
PLAN_JSON_STR="$(python3 - "$ROOT_DIR" "$PROFILE" "$CLIPS_DIR" "$CLIPS_CSV" "$STATIC_IMAGE" "$SCENARIOS_CSV" "$REPEATS" "$WARMUP_SEC" "$DURATION_SEC" "$COOLDOWN_SEC" "$LONG_MINUTES" "$INCLUDE_TOPOLOGY" "$TARGET_RES" "$SEED" "$BIN_PATH" "$VAAPI_BIN_PATH" <<'PY'
import json, os, random, re, sys

(
    root_dir, profile, clips_dir, clips_csv, static_image,
    scenarios_csv, repeats_override, warmup_s, duration_s,
    cooldown_s, long_min, include_topo, target_res, seed,
    bin_path, vaapi_bin
) = sys.argv[1:]

warmup_s = int(warmup_s)
duration_s = int(duration_s)
cooldown_s = int(cooldown_s)
long_min = int(long_min)
include_topo = include_topo == "1"
seed = int(seed)
rep_ov = int(repeats_override) if repeats_override.strip() else None

def split_list(s):
    if not s or not s.strip():
        return []
    return [p.strip() for p in re.split(r"[,;]+", s.strip()) if p.strip()]

selected_scenarios = set(split_list(scenarios_csv)) if scenarios_csv.strip() else None

clips = []
manifest_meta = {}
if clips_dir and os.path.isdir(clips_dir):
    mpath = os.path.join(clips_dir, "clips-manifest.json")
    if os.path.isfile(mpath):
        with open(mpath) as f:
            manifest = json.load(f)
        for item in manifest.get("clips", []):
            fname = item.get("file") or item.get("filename") or ""
            p = item.get("path") or (os.path.join(clips_dir, fname) if fname else "")
            if p and not os.path.isabs(p):
                p = os.path.normpath(os.path.join(clips_dir, os.path.basename(p)))
            if p and os.path.isfile(p):
                clips.append({
                    "name": item.get("variant_id") or item.get("name") or os.path.splitext(os.path.basename(p))[0],
                    "path": os.path.abspath(p),
                    "codec": item.get("codec_name") or item.get("codec") or "unknown",
                    "width": item.get("width", 0),
                    "height": item.get("height", 0),
                    "fps": float(item.get("fps", 30.0) or 30.0),
                    "bit_depth": item.get("bit_depth", 8),
                })

for cp in split_list(clips_csv):
    ap = os.path.abspath(cp)
    if os.path.isfile(ap) and all(c["path"] != ap for c in clips):
        clips.append({
            "name": os.path.splitext(os.path.basename(ap))[0],
            "path": ap,
            "codec": "unknown",
            "width": 0,
            "height": 0,
            "fps": 30.0,
            "bit_depth": 8,
        })

if not clips:
    for fallback_name in ("video4k.mp4", "video.mp4", "ronova.mp4", "eldreda.mp4"):
        fp = os.path.join(root_dir, fallback_name)
        if os.path.isfile(fp):
            clips.append({
                "name": os.path.splitext(fallback_name)[0],
                "path": os.path.abspath(fp),
                "codec": "unknown",
                "width": 0,
                "height": 0,
                "fps": 30.0,
                "bit_depth": 8,
            })

def find_primary_4k30():
    for c in clips:
        if "h264_4k30" in c["name"]:
            return c
    for c in clips:
        if "4k30" in c["name"] or c.get("width", 0) >= 3840:
            return c
    return clips[0] if clips else None

def find_1080p30():
    for c in clips:
        if "1080p30" in c["name"]:
            return c
    return None

primary = find_primary_4k30()
c1080 = find_1080p30()

runs = []

def want(scen):
    return selected_scenarios is None or scen in selected_scenarios

def add_run(scen, rnd, label, kind, decode_path, downscale, clip_info=None, target=None, run_warmup=None, run_dur=None, extra=None):
    w = warmup_s if run_warmup is None else run_warmup
    d = duration_s if run_dur is None else run_dur
    cpath = clip_info["path"] if clip_info else ""
    cname = clip_info["name"] if clip_info else ("static" if kind == "image" else "idle")
    nfps = clip_info.get("fps", 30.0) if clip_info else 0.0
    runs.append({
        "scenario": scen,
        "round": rnd,
        "label": label,
        "kind": kind,  # idle | image | video | occluded | long | topology
        "decode_path": decode_path,
        "downscale_mode": downscale,
        "target_res": target or target_res,
        "clip_name": cname,
        "clip_path": cpath,
        "codec": clip_info.get("codec", "unknown") if clip_info else "none",
        "nominal_fps": nfps,
        "warmup_s": w,
        "duration_s": d,
        "binary": vaapi_bin if decode_path == "vaapi" else bin_path,
        "extra": extra or {},
    })

# S0: Idle desktop baseline
if want("S0"):
    s0_dur = 15 if profile == "quick" else 30
    add_run("S0", 1, "idle_desktop", "idle", "none", "off", None, target_res, 0, s0_dur)

# S1: Static image
if want("S1") and static_image and os.path.isfile(static_image):
    r_s1 = rep_ov if rep_ov is not None else (1 if profile == "quick" else 2)
    for rnd in range(1, r_s1 + 1):
        add_run("S1", rnd, "static_image", "image", "image", "off",
                {"name": os.path.basename(static_image), "path": static_image, "codec": "image", "fps": 0.0},
                target_res, 3 if profile == "quick" else warmup_s, 15 if profile == "quick" else duration_s)

# S2a: Main matrix on primary 4K30 clip
if want("S2a") and primary is not None:
    if profile == "quick":
        r_s2a = rep_ov if rep_ov is not None else 1
        q_w = min(warmup_s, 5)
        q_d = min(duration_s, 20)
        cells = [("vaapi", "off"), ("vaapi", "gpu"), ("software", "off"), ("software", "gpu")]
    else:
        r_s2a = rep_ov if rep_ov is not None else 3
        q_w = warmup_s
        q_d = duration_s
        cells = [
            ("vaapi", "off"), ("vaapi", "auto"), ("vaapi", "cpu"), ("vaapi", "gpu"),
            ("software", "off"), ("software", "auto"), ("software", "cpu"), ("software", "gpu"),
        ]
    for rnd in range(1, r_s2a + 1):
        for dp, ds in cells:
            add_run("S2a", rnd, f"{primary['name']}_{dp}_{ds}", "video", dp, ds, primary, target_res, q_w, q_d)

# S2b: Other clips matrix (standard/full)
if want("S2b") and (profile in ("standard", "full") or selected_scenarios is not None):
    r_s2b = rep_ov if rep_ov is not None else 2
    other_clips = [c for c in clips if primary is None or c["path"] != primary["path"]]
    for rnd in range(1, r_s2b + 1):
        for c in other_clips:
            for dp, ds in (("vaapi", "off"), ("vaapi", "gpu"), ("software", "off")):
                add_run("S2b", rnd, f"{c['name']}_{dp}_{ds}", "video", dp, ds, c, target_res, warmup_s, duration_s)

# S3: Occluded/paused check (KDE Wayland)
if want("S3") and primary is not None and (profile in ("standard", "full") or selected_scenarios is not None):
    add_run("S3", 1, "occluded_fullscreen_vaapi_gpu", "occluded", "vaapi", "gpu", primary, target_res, 5, 60,
            {"pre_s": 15, "hidden_s": 30, "post_s": 15})

# S4: Software fallback explicit check
if want("S4") and primary is not None and (profile in ("standard", "full") or selected_scenarios is not None):
    r_s4 = rep_ov if rep_ov is not None else 2
    s4_clips = [c for c in (primary, c1080) if c is not None]
    for rnd in range(1, r_s4 + 1):
        for c in s4_clips:
            for ds in ("off", "cpu"):
                add_run("S4", rnd, f"swfallback_{c['name']}_{ds}", "video", "software", ds, c, target_res, warmup_s, duration_s,
                        {"is_sw_fallback_test": True})

# S6: Long run (full, or explicitly requested)
if want("S6") and primary is not None and (profile == "full" or selected_scenarios is not None):
    ldur = long_min * 60
    add_run("S6", 1, "long_vaapi_auto", "long", "vaapi", "auto", primary, target_res, warmup_s, ldur)
    add_run("S6", 1, "long_vaapi_gpu", "long", "vaapi", "gpu", primary, target_res, warmup_s, ldur)

# S7: Topology change (kscreen-doctor)
if want("S7") and primary is not None and (include_topo or (selected_scenarios is not None and "S7" in selected_scenarios)):
    add_run("S7", 1, "topology_hotplug_vaapi_gpu", "topology", "vaapi", "gpu", primary, target_res, warmup_s, 45)

# Randomize interleaved order per (scenario_group / round) while keeping S0 first and S6/S7 last
rng = random.Random(seed)
s0_runs = [r for r in runs if r["scenario"] == "S0"]
s1_runs = [r for r in runs if r["scenario"] == "S1"]
mid_runs = [r for r in runs if r["scenario"] in ("S2a", "S2b", "S4")]
late_runs = [r for r in runs if r["scenario"] in ("S3", "S6", "S7")]

# Interleave mid_runs round-by-round deterministically
by_round = {}
for r in mid_runs:
    by_round.setdefault(r["round"], []).append(r)
mid_shuffled = []
for rnd in sorted(by_round.keys()):
    bucket = list(by_round[rnd])
    rng.shuffle(bucket)
    mid_shuffled.extend(bucket)
rng.shuffle(s1_runs)

ordered = s0_runs + s1_runs + mid_shuffled + late_runs

for idx, r in enumerate(ordered, 1):
    r["seq"] = idx
    r["run_id"] = f"{idx:03d}_{r['scenario']}_r{r['round']}_{r['label']}"
    r["est_total_s"] = r["warmup_s"] + r["duration_s"] + (cooldown_s if idx < len(ordered) else 0) + 4

total_s = sum(r["est_total_s"] for r in ordered)
print(json.dumps({
    "profile": profile,
    "seed": seed,
    "clips_found": len(clips),
    "primary_clip": primary["name"] if primary else None,
    "total_runs": len(ordered),
    "est_total_sec": total_s,
    "est_total_min": round(total_s / 60.0, 2),
    "runs": ordered,
}, indent=2))
PY
)"

if [[ "$DRY_RUN" -eq 1 ]]; then
    python3 - "$PLAN_JSON_STR" <<'PY'
import json, sys
p = json.loads(sys.argv[1])
print(f"=== LINUX SUITE DRY-RUN PLAN (profile={p['profile']}, seed={p['seed']}) ===")
print(f"Clips found: {p['clips_found']} | Primary 4K30: {p['primary_clip']}")
print(f"Total runs : {p['total_runs']} | Estimated time: {p['est_total_sec']}s (~{p['est_total_min']} min)")
print()
print(f"{'#':>3} {'RunID':<46} {'Scen':<4} {'Path':<9} {'Down':<5} {'Warm':>4} {'Dur':>5} {'Est':>5}")
print("-" * 92)
for r in p["runs"]:
    print(f"{r['seq']:>3} {r['run_id'][:46]:<46} {r['scenario']:<4} {r['decode_path']:<9} {r['downscale_mode']:<5} {r['warmup_s']:>4} {r['duration_s']:>5} {r['est_total_s']:>5}")
PY
    exit 0
fi

# Helper: collect Linux environment snapshot and initial counter capability probe
collect_env_and_probe() {
    local env_out="$1"
    local cov_out="$2"
    local kde_raw="${OUT_DIR}/kde-env-raw.txt"
    if [[ -x "${ROOT_DIR}/scripts/collect-kde-env.sh" ]]; then
        bash "${ROOT_DIR}/scripts/collect-kde-env.sh" >"$kde_raw" 2>&1 || true
    fi
    python3 - "$ROOT_DIR" "$BIN_PATH" "$VAAPI_BIN_PATH" "$STATIC_IMAGE" "$CLIPS_DIR" "$NO_REDACT" "$kde_raw" "$env_out" "$cov_out" <<'PY'
import json, os, re, shutil, subprocess, sys

(root_dir, bin_path, vaapi_bin, static_img, clips_dir, no_redact_str, kde_raw, env_out, cov_out) = sys.argv[1:]
redact = no_redact_str != "1"

def run_cmd(cmd, timeout=5):
    try:
        p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=timeout)
        return p.returncode, p.stdout.strip()
    except Exception as e:
        return -1, str(e)

def red(s):
    if not redact or not isinstance(s, str):
        return s
    home = os.path.expanduser("~")
    user = os.environ.get("USER", "")
    if home:
        s = s.replace(home, "<HOME>")
    if user:
        s = re.sub(r'\b' + re.escape(user) + r'\b', "<USER>", s)
    return s

_, kernel = run_cmd(["uname", "-r"])
_, os_rel = run_cmd(["bash", "-lc", "grep -E '^(NAME|VERSION)=' /etc/os-release | tr '\n' ' '"])
_, bin_ver = run_cmd([bin_path, "--version"])
_, vaapi_bin_ver = run_cmd([vaapi_bin, "--version"])
_, ldd_out = run_cmd(["ldd", bin_path])
ffmpeg_linkage = "bundle-ffmpeg (static)" if "libavcodec.so" not in ldd_out else "system-dynamic"
_, va_ldd = run_cmd(["ldd", vaapi_bin])
vaapi_linkage = "bundle-ffmpeg (static)" if "libavcodec.so" not in va_ldd else "system-dynamic"
_, vaapi_strings = run_cmd(["bash", "-lc", f"strings '{vaapi_bin}' 2>/dev/null | grep -q 'vaapi' && echo yes || echo no"])
_, vainfo_out = run_cmd(["vainfo"])
_, kscreen_out = run_cmd(["kscreen-doctor", "-o"])
_, pprof = run_cmd(["powerprofilesctl", "get"])
_, ffmpeg_sys = run_cmd(["ffmpeg", "-version"])
_, ffmpeg_dec = run_cmd(["bash", "-lc", "ffmpeg -decoders 2>/dev/null | grep -E 'h264|hevc|vp9|av1' | awk '{print $2}' | tr '\n' ','"])

# DRM sysfs
drm_cards = []
drm_base = "/sys/class/drm"
if os.path.isdir(drm_base):
    for entry in sorted(os.listdir(drm_base)):
        if re.match(r"^card\d+$", entry):
            cdir = os.path.join(drm_base, entry)
            drv = os.path.basename(os.path.realpath(os.path.join(cdir, "device", "driver"))) if os.path.exists(os.path.join(cdir, "device", "driver")) else "unknown"
            rc6_path = os.path.join(cdir, "gt", "gt0", "rc6_residency_ms")
            freq_path = os.path.join(cdir, "gt", "gt0", "rps_act_freq_mhz")
            drm_cards.append({
                "card": entry,
                "driver": drv,
                "rc6_readable": os.access(rc6_path, os.R_OK),
                "freq_readable": os.access(freq_path, os.R_OK),
            })

# Coverage probe
def check_pid(name):
    rc, out = run_cmd(["pgrep", "-x", name])
    if rc == 0 and out.strip():
        return int(out.splitlines()[0])
    return None

plasma_pid = check_pid("plasmashell")
kwin_pid = check_pid("kwin_wayland")

def file_cov(path):
    if not os.path.exists(path):
        return {"status": "counter_unavailable", "reason": f"missing {path}"}
    try:
        with open(path, "r") as f:
            f.read(64)
        return {"status": "captured", "source": path}
    except PermissionError:
        return {"status": "needs_root", "reason": f"PermissionError reading {path}"}
    except Exception as e:
        return {"status": "failed", "reason": str(e)}

def fdinfo_cov(pid, label):
    if not pid:
        return {"status": "counter_unavailable", "reason": f"{label} process not running"}
    d = f"/proc/{pid}/fdinfo"
    try:
        entries = os.listdir(d)
        for e in entries[:40]:
            try:
                with open(os.path.join(d, e), "r") as fh:
                    txt = fh.read()
                if "drm-driver:" in txt:
                    return {"status": "captured", "source": d}
            except PermissionError:
                return {"status": "needs_root", "reason": f"PermissionError reading {d}"}
            except Exception:
                pass
        return {"status": "captured", "source": d, "note": "readable; waiting for DRM client"}
    except PermissionError:
        return {"status": "needs_root", "reason": f"PermissionError opening {d}"}

# Check intel_gpu_top / perf_event_paranoid
paranoid = "unknown"
if os.path.isfile("/proc/sys/kernel/perf_event_paranoid"):
    with open("/proc/sys/kernel/perf_event_paranoid") as f:
        paranoid = f.read().strip()

if not shutil.which("intel_gpu_top"):
    igt_cov = {"status": "counter_unavailable", "reason": f"intel_gpu_top not installed (perf_event_paranoid={paranoid})"}
else:
    rc, out = run_cmd(["timeout", "2", "intel_gpu_top", "-J", "-s", "500"])
    if rc in (0, 124) and "engines" in out:
        igt_cov = {"status": "captured", "source": "intel_gpu_top -J"}
    else:
        igt_cov = {"status": "needs_root", "reason": f"intel_gpu_top failed (perf_event_paranoid={paranoid})"}

rc6_cov = {"status": "captured", "source": "sysfs gt0/rc6_residency_ms"} if any(c["rc6_readable"] for c in drm_cards) else {"status": "counter_unavailable", "reason": "no readable gt0/rc6_residency_ms"}
freq_cov = {"status": "captured", "source": "sysfs gt0/rps_act_freq_mhz"} if any(c["freq_readable"] for c in drm_cards) else {"status": "counter_unavailable", "reason": "no readable rps_act_freq_mhz"}
shellcheck_cov = {"status": "captured", "source": shutil.which("shellcheck")} if shutil.which("shellcheck") else {"status": "counter_unavailable", "reason": "shellcheck not installed in PATH"}

coverage = {
    "M1_cpu_nativis_proc_stat": {"status": "captured", "source": "/proc/<pid>/stat"},
    "M1_cpu_plasmashell_proc_stat": file_cov(f"/proc/{plasma_pid}/stat") if plasma_pid else {"status": "counter_unavailable", "reason": "plasmashell not running"},
    "M1_cpu_kwin_proc_stat": file_cov(f"/proc/{kwin_pid}/stat") if kwin_pid else {"status": "counter_unavailable", "reason": "kwin_wayland not running"},
    "M2_ram_nativis_smaps_rollup": {"status": "captured", "source": "/proc/<pid>/smaps_rollup (Pss/Rss/Private_Dirty)"},
    "M2_ram_plasmashell_smaps_rollup": file_cov(f"/proc/{plasma_pid}/smaps_rollup") if plasma_pid else {"status": "counter_unavailable", "reason": "plasmashell not running"},
    "M2_ram_kwin_smaps_rollup": file_cov(f"/proc/{kwin_pid}/smaps_rollup") if kwin_pid else {"status": "counter_unavailable", "reason": "kwin_wayland not running"},
    "M2_ram_kwin_status_rss": file_cov(f"/proc/{kwin_pid}/status") if kwin_pid else {"status": "counter_unavailable", "reason": "kwin_wayland not running"},
    "M2_ram_system_meminfo": file_cov("/proc/meminfo"),
    "M2_shm_dev_shm": {"status": "captured", "source": "/dev/shm/nativis*"},
    "M3_gpu_nativis_fdinfo": {"status": "captured", "source": "/proc/<pid>/fdinfo/* (VAAPI active runs)"},
    "M3_gpu_plasmashell_fdinfo": fdinfo_cov(plasma_pid, "plasmashell"),
    "M3_gpu_kwin_fdinfo": fdinfo_cov(kwin_pid, "kwin_wayland"),
    "M3_gpu_intel_gpu_top": igt_cov,
    "M3_gpu_sysfs_rc6": rc6_cov,
    "M3_gpu_sysfs_freq": freq_cov,
    "M4_present_stats_shm_trace": {"status": "captured", "source": "NATIVIS_FRAME_TRACE (# present_stats)"},
    "M5_decoder_stream_meta_trace": {"status": "captured", "source": "NATIVIS_FRAME_TRACE (# stream_meta & # stream_counters)"},
    "tool_shellcheck": shellcheck_cov,
}

# System power source
ac_state = "unknown"
for root_ps in ("/sys/class/power_supply",):
    if os.path.isdir(root_ps):
        for ent in sorted(os.listdir(root_ps)):
            onl = os.path.join(root_ps, ent, "online")
            if os.path.isfile(onl):
                with open(onl) as f:
                    v = f.read().strip()
                ac_state = "AC" if v == "1" else "battery"
                break

# Display summary
displays = []
cur = {}
for line in kscreen_out.splitlines():
    m = re.match(r"^Output:\s+\d+\s+(\S+)", line.strip())
    if m:
        if cur:
            displays.append(cur)
        cur = {"name": m.group(1), "active_mode": None}
    elif "*" in line and "Modes:" in line and cur:
        mm = re.search(r"\d+:(\d+x\d+@[\d.]+)\*", line)
        if mm:
            cur["active_mode"] = mm.group(1)
if cur:
    displays.append(cur)

env = {
    "os": os_rel,
    "kernel": kernel,
    "cpu_count": os.cpu_count(),
    "power_source": ac_state,
    "power_profile": pprof,
    "perf_event_paranoid": paranoid,
    "binary_path": red(bin_path),
    "binary_version": bin_ver,
    "binary_ffmpeg_linkage": ffmpeg_linkage,
    "vaapi_binary_path": red(vaapi_bin),
    "vaapi_binary_version": vaapi_bin_ver,
    "vaapi_ffmpeg_linkage": vaapi_linkage,
    "vaapi_strings_present": vaapi_strings,
    "system_ffmpeg_line": ffmpeg_sys.splitlines()[0] if ffmpeg_sys else "unavailable",
    "system_ffmpeg_decoders_probe": ffmpeg_dec,
    "vainfo_excerpt": [ln.strip() for ln in vainfo_out.splitlines()[:8]],
    "drm_cards": drm_cards,
    "displays": displays,
    "session_type": os.environ.get("XDG_SESSION_TYPE", "unknown"),
    "desktop": os.environ.get("XDG_CURRENT_DESKTOP", "unknown"),
    "plasmashell_pid": plasma_pid,
    "kwin_wayland_pid": kwin_pid,
    "static_image": red(static_img),
    "clips_dir": red(clips_dir),
    "redacted": redact,
}

with open(env_out, "w") as f:
    json.dump(env, f, indent=2)
with open(cov_out, "w") as f:
    json.dump(coverage, f, indent=2)
PY
}

# Write high-res Python sampler script into OUT_DIR/.bin/sampler.py
mkdir -p "${OUT_DIR}/.bin"
SAMPLER_PY="${OUT_DIR}/.bin/sampler.py"
cat <<'PY' > "$SAMPLER_PY"
#!/usr/bin/env python3
"""Low-overhead explicit-PID Linux sampler for nativis evidence suite."""
import csv, os, re, signal, subprocess, sys, time

out_dir = sys.argv[1]
interval_ms = int(sys.argv[2])
nativis_pid_file = sys.argv[3]
phase_file = sys.argv[4]
target_plasma = int(sys.argv[5]) if sys.argv[5] not in ("", "0") else None
target_kwin = int(sys.argv[6]) if sys.argv[6] not in ("", "0") else None

interval_s = max(0.1, interval_ms / 1000.0)
clk_tck = os.sysconf(os.sysconf_names["SC_CLK_TCK"])
nproc = os.cpu_count() or 1
self_pid = os.getpid()

stop_flag = False
def on_sig(_sig, _frm):
    global stop_flag
    stop_flag = True
signal.signal(signal.SIGTERM, on_sig)
signal.signal(signal.SIGINT, on_sig)

def read_file(p):
    with open(p, "r") as f:
        return f.read()

def get_phase():
    try:
        return read_file(phase_file).strip() or "unknown"
    except Exception:
        return "unknown"

def read_nativis_root():
    try:
        t = read_file(nativis_pid_file).strip()
        return int(t) if t else None
    except Exception:
        return None

def collect_tree(root_pid):
    if not root_pid or not os.path.isdir(f"/proc/{root_pid}"):
        return []
    seen = []
    q = [root_pid]
    s = {root_pid}
    while q:
        cur = q.pop(0)
        seen.append(cur)
        tdir = f"/proc/{cur}/task"
        try:
            for tid in os.listdir(tdir):
                ch_f = os.path.join(tdir, tid, "children")
                try:
                    for ch in read_file(ch_f).split():
                        cp = int(ch)
                        if cp not in s and os.path.isdir(f"/proc/{cp}"):
                            s.add(cp)
                            q.append(cp)
                except Exception:
                    pass
        except Exception:
            pass
    return seen

def read_proc_stat(pid):
    try:
        line = read_file(f"/proc/{pid}/stat")
        rp = line.rfind(")")
        rest = line[rp + 2:].split()
        # rest[11] is utime (field 14), rest[12] is stime (field 15)
        utime = int(rest[11])
        stime = int(rest[12])
        return utime, stime
    except Exception:
        return None

def read_proc_status(pid):
    out = {}
    try:
        for ln in read_file(f"/proc/{pid}/status").splitlines():
            if ":" not in ln:
                continue
            k, v = ln.split(":", 1)
            k = k.strip()
            if k in ("VmRSS", "RssAnon", "RssFile", "RssShmem", "VmSwap", "Threads", "voluntary_ctxt_switches", "nonvoluntary_ctxt_switches"):
                m = re.match(r"(\d+)", v.strip())
                if m:
                    out[k] = int(m.group(1))
    except Exception:
        pass
    return out

def read_smaps_rollup(pid):
    out = {}
    try:
        txt = read_file(f"/proc/{pid}/smaps_rollup")
        for ln in txt.splitlines():
            if ":" not in ln:
                continue
            k, v = ln.split(":", 1)
            k = k.strip()
            if k in ("Rss", "Pss", "Pss_Anon", "Pss_File", "Pss_Shmem", "Private_Dirty", "Private_Clean", "Shared_Dirty", "Shared_Clean", "Swap"):
                m = re.match(r"(\d+)", v.strip())
                if m:
                    out[k] = int(m.group(1))
        return out, "captured"
    except PermissionError:
        return {}, "needs_root"
    except FileNotFoundError:
        return {}, "exited"
    except Exception:
        return {}, "failed"

def parse_size_bytes(val):
    m = re.match(r"(\d+)\s*([KMG]i?B)?", val.strip(), re.I)
    if not m:
        return 0
    num = int(m.group(1))
    unit = (m.group(2) or "").lower()
    if unit.startswith("k"):
        return num * 1024
    if unit.startswith("m"):
        return num * 1024 * 1024
    if unit.startswith("g"):
        return num * 1024 * 1024 * 1024
    return num

def parse_ns(val):
    m = re.match(r"(\d+)", val.strip())
    return int(m.group(1)) if m else 0

def read_fdinfo_drm(pid):
    clients = {}
    d = f"/proc/{pid}/fdinfo"
    try:
        names = os.listdir(d)
    except PermissionError:
        return None, "needs_root"
    except Exception:
        return [], "exited"
    for fn in names:
        try:
            txt = read_file(os.path.join(d, fn))
        except Exception:
            continue
        if "drm-driver:" not in txt:
            continue
        info = {
            "driver": "unknown", "pdev": "unknown", "client_id": fn,
            "eng_render_ns": 0, "eng_video_ns": 0, "eng_video_enhance_ns": 0, "eng_copy_ns": 0,
            "resident_bytes": 0, "total_bytes": 0, "shared_bytes": 0,
        }
        for ln in txt.splitlines():
            if ":" not in ln:
                continue
            k, v = ln.split(":", 1)
            k = k.strip()
            v = v.strip()
            if k == "drm-driver":
                info["driver"] = v
            elif k == "drm-pdev":
                info["pdev"] = v
            elif k == "drm-client-id":
                info["client_id"] = v
            elif k == "drm-engine-render":
                info["eng_render_ns"] = parse_ns(v)
            elif k == "drm-engine-video":
                info["eng_video_ns"] = parse_ns(v)
            elif k == "drm-engine-video-enhance":
                info["eng_video_enhance_ns"] = parse_ns(v)
            elif k == "drm-engine-copy":
                info["eng_copy_ns"] = parse_ns(v)
            elif k.startswith("drm-resident-"):
                info["resident_bytes"] += parse_size_bytes(v)
            elif k.startswith("drm-total-"):
                info["total_bytes"] += parse_size_bytes(v)
            elif k.startswith("drm-shared-"):
                info["shared_bytes"] += parse_size_bytes(v)
        key = (info["pdev"], info["client_id"])
        clients[key] = info
    return list(clients.values()), "captured"

def read_sys_cpu():
    try:
        for ln in read_file("/proc/stat").splitlines():
            if ln.startswith("cpu "):
                vals = [int(x) for x in ln.split()[1:9]]
                total = sum(vals)
                idle = vals[3] + vals[4]
                return total, idle
    except Exception:
        pass
    return None

def read_meminfo():
    out = {}
    try:
        for ln in read_file("/proc/meminfo").splitlines():
            if ":" not in ln:
                continue
            k, v = ln.split(":", 1)
            k = k.strip()
            if k in ("MemTotal", "MemAvailable", "MemFree", "Buffers", "Cached", "Shmem", "SwapTotal", "SwapFree"):
                m = re.match(r"(\d+)", v.strip())
                if m:
                    out[k] = int(m.group(1))
    except Exception:
        pass
    return out

def read_cpu_freq_mhz():
    vals = []
    base = "/sys/devices/system/cpu/cpufreq"
    try:
        for pol in os.listdir(base):
            p = os.path.join(base, pol, "scaling_cur_freq")
            if os.path.isfile(p):
                vals.append(int(read_file(p).strip()) / 1000.0)
    except Exception:
        pass
    return f"{(sum(vals)/len(vals)):.1f}" if vals else ""

def read_drm_sysfs():
    freq = ""
    rc6 = ""
    for card in ("card1", "card0"):
        fp = f"/sys/class/drm/{card}/gt/gt0/rps_act_freq_mhz"
        rp = f"/sys/class/drm/{card}/gt/gt0/rc6_residency_ms"
        if os.path.isfile(fp) and not freq:
            try:
                freq = read_file(fp).strip()
            except Exception:
                pass
        if os.path.isfile(rp) and not rc6:
            try:
                rc6 = read_file(rp).strip()
            except Exception:
                pass
    return freq, rc6

def read_temp_c():
    mx = None
    base = "/sys/class/thermal"
    try:
        for z in os.listdir(base):
            tp = os.path.join(base, z, "temp")
            if os.path.isfile(tp):
                v = int(read_file(tp).strip()) / 1000.0
                if -20 < v < 130:
                    mx = v if mx is None else max(mx, v)
    except Exception:
        pass
    return f"{mx:.1f}" if mx is not None else ""

def read_shm_entries():
    entries = []
    total = 0
    try:
        for fn in sorted(os.listdir("/dev/shm")):
            if "nativis" in fn:
                fp = os.path.join("/dev/shm", fn)
                st = os.stat(fp)
                entries.append((fn, st.st_ino, st.st_size, st.st_mtime_ns))
                total += st.st_size
    except Exception:
        pass
    return entries, total

f_samp = open(os.path.join(out_dir, "sampler.csv"), "w", newline="")
w_samp = csv.writer(f_samp)
w_samp.writerow([
    "utc_ms", "elapsed_s", "phase", "role", "pid", "cpu_pct", "utime_ticks", "stime_ticks",
    "threads", "ctxt_vol", "ctxt_nonvol", "vm_rss_kb", "rss_anon_kb", "rss_file_kb", "rss_shmem_kb",
    "vm_swap_kb", "smaps_rss_kb", "pss_kb", "pss_anon_kb", "pss_file_kb", "pss_shmem_kb",
    "private_dirty_kb", "private_clean_kb", "shared_dirty_kb", "shared_clean_kb", "smaps_swap_kb", "smaps_access"
])

f_sys = open(os.path.join(out_dir, "system.csv"), "w", newline="")
w_sys = csv.writer(f_sys)
w_sys.writerow([
    "utc_ms", "elapsed_s", "phase", "sys_cpu_pct", "cpu_freq_mhz", "mem_total_kb", "mem_avail_kb",
    "mem_free_kb", "buffers_kb", "cached_kb", "shmem_kb", "swap_used_kb", "drm_freq_mhz",
    "drm_rc6_ms", "temp_max_c", "shm_total_bytes"
])

f_gpu = open(os.path.join(out_dir, "gpu-fdinfo.csv"), "w", newline="")
w_gpu = csv.writer(f_gpu)
w_gpu.writerow([
    "utc_ms", "elapsed_s", "pid", "role", "pdev", "client_id", "driver",
    "eng_render_ns", "eng_video_ns", "eng_video_enhance_ns", "eng_copy_ns",
    "resident_bytes", "total_bytes", "shared_bytes"
])

f_shm = open(os.path.join(out_dir, "shm.csv"), "w", newline="")
w_shm = csv.writer(f_shm)
w_shm.writerow(["utc_ms", "name", "inode", "size_bytes", "mtime_ns"])

f_noise = open(os.path.join(out_dir, "noise.csv"), "w", newline="")
w_noise = csv.writer(f_noise)
w_noise.writerow(["utc_ms", "pid", "comm", "cpu_pct", "rss_kb"])

t0 = time.monotonic()
prev_proc = {}
prev_sys_cpu = read_sys_cpu()
prev_noise_t = t0
prev_noise_ticks = {}

def sample_noise(now_m, utc_ms, tracked_pids):
    global prev_noise_t, prev_noise_ticks
    dt = now_m - prev_noise_t
    if dt < 1.8:
        return
    cur_ticks = {}
    items = []
    for fn in os.listdir("/proc"):
        if not fn.isdigit():
            continue
        p = int(fn)
        if p in tracked_pids:
            continue
        try:
            line = read_file(f"/proc/{p}/stat")
            lp = line.find("(")
            rp = line.rfind(")")
            comm = line[lp + 1:rp]
            rest = line[rp + 2:].split()
            ticks = int(rest[11]) + int(rest[12])
            rss_kb = int(rest[21]) * 4
            cur_ticks[p] = ticks
            if p in prev_noise_ticks and ticks >= prev_noise_ticks[p]:
                pct = ((ticks - prev_noise_ticks[p]) / clk_tck) / (dt * nproc) * 100.0
                if pct > 0.2:
                    items.append((pct, p, comm, rss_kb))
        except Exception:
            pass
    prev_noise_t = now_m
    prev_noise_ticks = cur_ticks
    items.sort(reverse=True)
    for pct, p, comm, rss_kb in items[:5]:
        w_noise.writerow([utc_ms, p, comm, f"{pct:.2f}", rss_kb])

while not stop_flag:
    now_m = time.monotonic()
    utc_ms = int(time.time() * 1000)
    elapsed_s = now_m - t0
    phase = get_phase()

    n_root = read_nativis_root()
    tree_pids = collect_tree(n_root)
    targets = []
    for idx, pid in enumerate(tree_pids):
        targets.append((pid, "nativis" if idx == 0 else "nativis_child"))
    if target_plasma:
        targets.append((target_plasma, "plasmashell"))
    if target_kwin:
        targets.append((target_kwin, "kwin_wayland"))
    targets.append((self_pid, "sampler"))

    tracked_set = {p for p, _ in targets}
    for pid, role in targets:
        st = read_proc_stat(pid)
        if st is None:
            continue
        utime, stime = st
        cpu_pct = ""
        if pid in prev_proc:
            p_t, p_u, p_s = prev_proc[pid]
            dt = now_m - p_t
            du = (utime + stime) - (p_u + p_s)
            if dt > 0 and du >= 0:
                cpu_pct = f"{(du / clk_tck) / (dt * nproc) * 100.0:.3f}"
        prev_proc[pid] = (now_m, utime, stime)

        st_map = read_proc_status(pid)
        smaps, s_acc = read_smaps_rollup(pid)
        w_samp.writerow([
            utc_ms, f"{elapsed_s:.3f}", phase, role, pid, cpu_pct, utime, stime,
            st_map.get("Threads", ""), st_map.get("voluntary_ctxt_switches", ""), st_map.get("nonvoluntary_ctxt_switches", ""),
            st_map.get("VmRSS", ""), st_map.get("RssAnon", ""), st_map.get("RssFile", ""), st_map.get("RssShmem", ""),
            st_map.get("VmSwap", ""),
            smaps.get("Rss", ""), smaps.get("Pss", ""), smaps.get("Pss_Anon", ""), smaps.get("Pss_File", ""),
            smaps.get("Pss_Shmem", ""), smaps.get("Private_Dirty", ""), smaps.get("Private_Clean", ""),
            smaps.get("Shared_Dirty", ""), smaps.get("Shared_Clean", ""), smaps.get("Swap", ""), s_acc
        ])

        if role != "sampler":
            fdi_list, fdi_stat = read_fdinfo_drm(pid)
            if fdi_list is not None:
                for cl in fdi_list:
                    w_gpu.writerow([
                        utc_ms, f"{elapsed_s:.3f}", pid, role, cl["pdev"], cl["client_id"], cl["driver"],
                        cl["eng_render_ns"], cl["eng_video_ns"], cl["eng_video_enhance_ns"], cl["eng_copy_ns"],
                        cl["resident_bytes"], cl["total_bytes"], cl["shared_bytes"]
                    ])

    cur_sys_cpu = read_sys_cpu()
    sys_cpu_pct = ""
    if cur_sys_cpu and prev_sys_cpu:
        dtot = cur_sys_cpu[0] - prev_sys_cpu[0]
        didl = cur_sys_cpu[1] - prev_sys_cpu[1]
        if dtot > 0:
            sys_cpu_pct = f"{(dtot - didl) / dtot * 100.0:.2f}"
    prev_sys_cpu = cur_sys_cpu

    mi = read_meminfo()
    swap_used = max(0, mi.get("SwapTotal", 0) - mi.get("SwapFree", 0)) if "SwapTotal" in mi else ""
    drm_freq, drm_rc6 = read_drm_sysfs()
    shm_entries, shm_total = read_shm_entries()
    for sname, sino, ssz, smtime in shm_entries:
        w_shm.writerow([utc_ms, sname, sino, ssz, smtime])

    w_sys.writerow([
        utc_ms, f"{elapsed_s:.3f}", phase, sys_cpu_pct, read_cpu_freq_mhz(),
        mi.get("MemTotal", ""), mi.get("MemAvailable", ""), mi.get("MemFree", ""),
        mi.get("Buffers", ""), mi.get("Cached", ""), mi.get("Shmem", ""), swap_used,
        drm_freq, drm_rc6, read_temp_c(), shm_total
    ])

    sample_noise(now_m, utc_ms, tracked_set)
    f_samp.flush(); f_sys.flush(); f_gpu.flush(); f_shm.flush(); f_noise.flush()

    sleep_for = interval_s - (time.monotonic() - now_m)
    if sleep_for > 0.01:
        time.sleep(sleep_for)

f_samp.close(); f_sys.close(); f_gpu.close(); f_shm.close(); f_noise.close()
PY
chmod +x "$SAMPLER_PY"

# S3 GTK4 fullscreen occlusion helper
OCCLUDE_PY="${OUT_DIR}/.bin/occlude.py"
cat <<'PY' > "$OCCLUDE_PY"
#!/usr/bin/env python3
import signal, sys
import gi
gi.require_version("Gtk", "4.0")
from gi.repository import Gtk, GLib

dur_s = int(sys.argv[1]) if len(sys.argv) > 1 else 30

def on_activate(app):
    win = Gtk.ApplicationWindow(application=app)
    win.set_title("Nativis S3 Occlusion Test")
    win.set_decorated(False)
    box = Gtk.Box()
    lbl = Gtk.Label(label="Nativis S3 Occlusion Window (Full-screen coverage test)")
    box.append(lbl)
    win.set_child(box)
    win.present()
    win.fullscreen()
    GLib.timeout_add_seconds(dur_s, app.quit)

app = Gtk.Application(application_id="org.nativis.s3occlude")
app.connect("activate", on_activate)
signal.signal(signal.SIGTERM, lambda *_: app.quit())
app.run(None)
PY
chmod +x "$OCCLUDE_PY"

# Helper to launch and validate one run
execute_run() {
    local run_json="$1"
    local run_id scenario kind decode_path downscale target clip_path clip_name warmup_s dur_s bin_use
    run_id="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["run_id"])' "$run_json")"
    scenario="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["scenario"])' "$run_json")"
    kind="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["kind"])' "$run_json")"
    decode_path="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["decode_path"])' "$run_json")"
    downscale="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["downscale_mode"])' "$run_json")"
    target="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["target_res"])' "$run_json")"
    clip_path="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["clip_path"])' "$run_json")"
    clip_name="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["clip_name"])' "$run_json")"
    warmup_s="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["warmup_s"])' "$run_json")"
    dur_s="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["duration_s"])' "$run_json")"
    bin_use="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["binary"])' "$run_json")"

    local rdir="${OUT_DIR}/runs/${run_id}"
    mkdir -p "$rdir"
    printf '%s\n' "$run_json" > "${rdir}/plan-run.json"

    stop_all_nativis
    local alive_check
    alive_check="$(pgrep -x nativis || true)"
    if [[ -n "$alive_check" ]]; then
        log_info "WARN: stale nativis PID remained before run ${run_id}: ${alive_check}"
    fi

    local plasma_pid kwin_pid
    plasma_pid="$(pgrep -x plasmashell | head -n 1 || true)"
    kwin_pid="$(pgrep -x kwin_wayland | head -n 1 || true)"

    local pid_file="${rdir}/.nativis.pid"
    local phase_file="${rdir}/.phase"
    local trace_file="${rdir}/trace-frames.csv"
    local stdout_file="${rdir}/app-stdout.log"
    : > "$pid_file"
    printf 'warmup\n' > "$phase_file"

    python3 "$SAMPLER_PY" "$rdir" "$SAMPLE_INTERVAL_MS" "$pid_file" "$phase_file" "${plasma_pid:-0}" "${kwin_pid:-0}" &
    SAMPLER_PID=$!

    local start_utc_ms app_pid="" app_rc=0 daemon_handoff=0 hung=0
    start_utc_ms="$(date +%s%3N)"
    local steady_start_utc_ms="$start_utc_ms"
    local steady_end_utc_ms="$start_utc_ms"

    if [[ "$kind" == "idle" ]]; then
        printf 'steady\n' > "$phase_file"
        steady_start_utc_ms="$(date +%s%3N)"
        sleep "$dur_s"
        steady_end_utc_ms="$(date +%s%3N)"
        printf 'done\n' > "$phase_file"
    else
        local dec_env="auto"
        if [[ "$decode_path" == "vaapi" ]]; then
            dec_env="hardware"
        elif [[ "$decode_path" == "software" ]]; then
            dec_env="software"
        fi

        if [[ "$kind" != "image" ]]; then
            export NATIVIS_DECODE="$dec_env"
            export NATIVIS_VIDEO_DOWNSCALE="$downscale"
            export NATIVIS_TARGET_RESOLUTION="$target"
        else
            unset NATIVIS_DECODE NATIVIS_VIDEO_DOWNSCALE NATIVIS_TARGET_RESOLUTION || true
        fi
        export NATIVIS_FRAME_TRACE="$trace_file"
        export RUST_LOG="${RUST_LOG:-info,nativis_plugin_video=debug}"

        log_info "Run ${run_id}: bin=${bin_use} decode=${dec_env} downscale=${downscale} target=${target} warmup=${warmup_s}s steady=${dur_s}s"
        "$bin_use" --no-gui "$clip_path" >"$stdout_file" 2>&1 &
        app_pid=$!
        printf '%s\n' "$app_pid" > "$pid_file"

        # Wait warmup (checking liveness)
        local w_elapsed=0
        while [[ $w_elapsed -lt $warmup_s ]]; do
            if ! kill -0 "$app_pid" 2>/dev/null; then
                break
            fi
            sleep 1
            w_elapsed=$((w_elapsed + 1))
        done

        printf 'steady\n' > "$phase_file"
        steady_start_utc_ms="$(date +%s%3N)"

        if [[ "$kind" == "occluded" ]]; then
            printf 'hidden_pre\n' > "$phase_file"
            sleep 15
            printf 'hidden_occluded\n' > "$phase_file"
            python3 "$OCCLUDE_PY" 30 >/dev/null 2>&1 &
            OCCLUDE_PID=$!
            wait "$OCCLUDE_PID" 2>/dev/null || true
            OCCLUDE_PID=""
            printf 'hidden_post\n' > "$phase_file"
            sleep 15
        elif [[ "$kind" == "topology" ]]; then
            local disp_name=""
            disp_name="$(kscreen-doctor -o 2>/dev/null | awk '/^Output:/{print $3}' | grep -v 'eDP' | head -n 1 || true)"
            if [[ -n "$disp_name" ]]; then
                TOPOLOGY_SAVED=1
                TOPOLOGY_OUTPUT_ARGS="output.${disp_name}.enable"
                printf 'topo_baseline\n' > "$phase_file"
                sleep 10
                printf 'topo_disabled\n' > "$phase_file"
                kscreen-doctor "output.${disp_name}.disable" >/dev/null 2>&1 || true
                sleep 15
                printf 'topo_restored\n' > "$phase_file"
                kscreen-doctor "output.${disp_name}.enable" >/dev/null 2>&1 || true
                sleep 20
            else
                sleep "$dur_s"
            fi
        else
            local elapsed=0
            local last_activity_t last_sz=-1
            last_activity_t="$(date +%s)"
            while [[ $elapsed -lt $dur_s ]]; do
                if ! kill -0 "$app_pid" 2>/dev/null; then
                    break
                fi
                local cur_sz=0
                cur_sz=$(( $(stat -c%s "$stdout_file" 2>/dev/null || echo 0) + $(stat -c%s "$trace_file" 2>/dev/null || echo 0) ))
                if [[ "$cur_sz" -ne "$last_sz" ]]; then
                    last_sz="$cur_sz"
                    last_activity_t="$(date +%s)"
                elif (( $(date +%s) - last_activity_t > MAX_SILENCE_SEC )); then
                    hung=1
                    log_info "WARN: run ${run_id} exceeded MaxSilenceSec=${MAX_SILENCE_SEC}s"
                    break
                fi
                sleep 1
                elapsed=$((elapsed + 1))
            done
        fi

        steady_end_utc_ms="$(date +%s%3N)"
        printf 'cooldown\n' > "$phase_file"

        # Graceful stop WITHOUT NATIVIS_FRAME_TRACE set
        (unset NATIVIS_FRAME_TRACE NATIVIS_DECODE NATIVIS_VIDEO_DOWNSCALE NATIVIS_TARGET_RESOLUTION; "$bin_use" stop >/dev/null 2>&1 || true)
        local gw=0
        while kill -0 "$app_pid" 2>/dev/null && [[ $gw -lt 16 ]]; do
            sleep 0.5
            gw=$((gw + 1))
        done
        if kill -0 "$app_pid" 2>/dev/null; then
            kill -TERM "$app_pid" 2>/dev/null || true
            sleep 1
        fi
        wait "$app_pid" 2>/dev/null || app_rc=$?
        unset NATIVIS_FRAME_TRACE NATIVIS_DECODE NATIVIS_VIDEO_DOWNSCALE NATIVIS_TARGET_RESOLUTION || true
    fi

    if [[ -n "$SAMPLER_PID" ]] && kill -0 "$SAMPLER_PID" 2>/dev/null; then
        kill -TERM "$SAMPLER_PID" 2>/dev/null || true
        wait "$SAMPLER_PID" 2>/dev/null || true
    fi
    SAMPLER_PID=""

    # Validate run & write run-meta.json
    python3 - "$rdir" "$run_json" "$start_utc_ms" "$steady_start_utc_ms" "$steady_end_utc_ms" "${app_pid:-0}" "$app_rc" "$hung" "$NO_REDACT" <<'PY'
import json, os, re, sys

(rdir, run_json_s, start_ms, s_start_ms, s_end_ms, app_pid, app_rc, hung_s, no_redact_s) = sys.argv[1:]
run = json.loads(run_json_s)
start_ms = int(start_ms)
s_start_ms = int(s_start_ms)
s_end_ms = int(s_end_ms)
hung = hung_s == "1"
redact = no_redact_s != "1"

def red(s):
    if not redact or not isinstance(s, str):
        return s
    home = os.path.expanduser("~")
    user = os.environ.get("USER", "")
    if home:
        s = s.replace(home, "<HOME>")
    if user:
        s = re.sub(r'\b' + re.escape(user) + r'\b', "<USER>", s)
    return s

stdout_p = os.path.join(rdir, "app-stdout.log")
trace_p = os.path.join(rdir, "trace-frames.csv")
stdout_txt = open(stdout_p, errors="replace").read() if os.path.isfile(stdout_p) else ""

if redact and stdout_txt:
    with open(stdout_p, "w") as f:
        f.write(red(stdout_txt))

reasons = []
daemon_handoff = "Daemon is already running" in stdout_txt
if daemon_handoff:
    reasons.append("ipc_handoff_daemon_already_running")
if hung:
    reasons.append("hang_max_silence_exceeded")

steady_actual_s = (s_end_ms - s_start_ms) / 1000.0
expected_s = float(run["duration_s"])
if expected_s > 0 and steady_actual_s < 0.90 * expected_s:
    reasons.append(f"short_steady_window({steady_actual_s:.1f}s<{0.90*expected_s:.1f}s)")

# Inspect stdout for active mode & downscale lines
log_modes = [x.rstrip(",);") for x in re.findall(r"mode=(\S+)", stdout_txt)]
log_downs = [x.rstrip(",);") for x in re.findall(r"downscale=(\S+)", stdout_txt)]
log_targets = [x.rstrip(",);") for x in re.findall(r"target=(\S+)", stdout_txt)]
warnings = []
for ln in stdout_txt.splitlines():
    clean_ln = re.sub(r"\x1b\[[0-9;]*m", "", ln)
    if re.search(r"\b(WARN|ERROR)\b", clean_ln):
        warnings.append(red(clean_ln.strip()))

trace_rows = 0
present_stats_rows = 0
stream_meta_lines = []
throttler_events = []
if os.path.isfile(trace_p):
    with open(trace_p, errors="replace") as f:
        for ln in f:
            s = ln.strip()
            if not s:
                continue
            if s.startswith("# present_stats"):
                present_stats_rows += 1
            elif s.startswith("# stream_meta"):
                stream_meta_lines.append(s)
            elif s.startswith("# throttler"):
                throttler_events.append(s)
            elif not s.startswith("#") and not s.startswith("frame_id,") and not s.startswith("frame_idx,"):
                trace_rows += 1

if run["kind"] in ("video", "occluded", "long", "topology"):
    if not log_modes:
        reasons.append("missing_decode_mode_in_log")
    if trace_rows == 0:
        reasons.append("empty_trace_frames")

# Note: Software decode (S4/software) is allowed to miss target fps; record fps_gate_passed separately in analyzer,
# only fail validity on harness errors (handoff, hang, short window, empty trace).
meta = {
    "run_id": run["run_id"],
    "scenario": run["scenario"],
    "round": run["round"],
    "label": run["label"],
    "kind": run["kind"],
    "decode_path": run["decode_path"],
    "downscale_mode": run["downscale_mode"],
    "target_res": run["target_res"],
    "clip": red(run["clip_path"]),
    "clip_name": run["clip_name"],
    "codec": run["codec"],
    "nominal_fps": run["nominal_fps"],
    "warmup_s": run["warmup_s"],
    "duration_s": run["duration_s"],
    "start_utc_ms": start_ms,
    "steady_start_utc_ms": s_start_ms,
    "steady_end_utc_ms": s_end_ms,
    "steady_actual_s": round(steady_actual_s, 3),
    "app_pid": int(app_pid),
    "app_rc": int(app_rc),
    "daemon_handoff": daemon_handoff,
    "hung": hung,
    "observed_modes": sorted(set(log_modes)),
    "observed_downscales": sorted(set(log_downs)),
    "observed_targets": sorted(set(log_targets)),
    "trace_rows": trace_rows,
    "present_stats_rows": present_stats_rows,
    "stream_meta": stream_meta_lines,
    "throttler_events": throttler_events,
    "warnings_count": len(warnings),
    "warnings": warnings[:50],
    "valid": len(reasons) == 0,
    "invalid_reason": ";".join(reasons),
}

with open(os.path.join(rdir, "run-meta.json"), "w") as f:
    json.dump(meta, f, indent=2)
with open(os.path.join(rdir, "warnings.txt"), "w") as f:
    f.write("\n".join(warnings) + ("\n" if warnings else ""))
print(f"META_VALID={str(meta['valid']).lower()} REASON={meta['invalid_reason']}")
PY
}

# Collect environment and coverage baseline
collect_env_and_probe "${OUT_DIR}/env.json" "${OUT_DIR}/coverage.json"

if [[ "$PREFLIGHT_ONLY" -eq 1 ]]; then
    log_info "=== LINUX PREFLIGHT CHECKS ==="
    backup_state_and_arm_trap
    if [[ -z "$STATIC_IMAGE" || ! -f "$STATIC_IMAGE" ]]; then
        log_info "FAIL: static image nativis-sample.png not found for launch smoke test."
        exit 1
    fi
    PF_DIR="${OUT_DIR}/preflight"
    mkdir -p "$PF_DIR"
    export NATIVIS_FRAME_TRACE="${PF_DIR}/trace-frames.csv"
    export RUST_LOG="info"
    "$BIN_PATH" --no-gui "$STATIC_IMAGE" >"${PF_DIR}/app-stdout.log" 2>&1 &
    PF_PID=$!
    sleep 3
    HANDOFF=0
    if grep -q "Daemon is already running" "${PF_DIR}/app-stdout.log" 2>/dev/null; then
        HANDOFF=1
    fi
    ALIVE=0
    if kill -0 "$PF_PID" 2>/dev/null; then
        ALIVE=1
    fi
    # Verify §8.1: running status while NATIVIS_FRAME_TRACE is set must NOT truncate trace
    PRE_SZ="$(stat -c%s "$NATIVIS_FRAME_TRACE" 2>/dev/null || echo 0)"
    "$BIN_PATH" status >"${PF_DIR}/status.log" 2>&1 || true
    POST_SZ="$(stat -c%s "$NATIVIS_FRAME_TRACE" 2>/dev/null || echo 0)"
    sleep 2
    # Clean stop with trace env unset
    (unset NATIVIS_FRAME_TRACE; "$BIN_PATH" stop >/dev/null 2>&1 || true)
    wait "$PF_PID" 2>/dev/null || true
    unset NATIVIS_FRAME_TRACE

    FINAL_SZ="$(stat -c%s "${PF_DIR}/trace-frames.csv" 2>/dev/null || echo 0)"
    PRESENT_CNT="$(grep -c "^# present_stats" "${PF_DIR}/trace-frames.csv" 2>/dev/null || true)"
    PRESENT_CNT="${PRESENT_CNT:-0}"

    python3 - "${OUT_DIR}/env.json" "${OUT_DIR}/coverage.json" "$HANDOFF" "$ALIVE" "$PRE_SZ" "$POST_SZ" "$FINAL_SZ" "$PRESENT_CNT" <<'PY'
import json, sys
env_p, cov_p, handoff, alive, pre_sz, post_sz, final_sz, pcnt = sys.argv[1:]
env = json.load(open(env_p))
cov = json.load(open(cov_p))
handoff = handoff == "1"
alive = alive == "1"
pre_sz, post_sz, final_sz, pcnt = int(pre_sz), int(post_sz), int(final_sz), int(pcnt)

print(f"Host: {env['os']} | kernel {env['kernel']} | desktop {env['desktop']} ({env['session_type']})")
print(f"Binary: {env['binary_version']} | linkage={env['binary_ffmpeg_linkage']} | VAAPI strings={env['vaapi_strings_present']}")
print(f"Power: {env['power_source']} | profile={env['power_profile']} | perf_event_paranoid={env['perf_event_paranoid']}")
print(f"Smoke test (5s nativis-sample.png): alive={alive} handoff={handoff} status_no_truncate=({pre_sz}->{post_sz}) trace_final_bytes={final_sz} present_stats_rows={pcnt}")
print()
print(f"{'Metric':<35} {'Status':<20} {'Detail'}")
print("-" * 90)
for k, v in cov.items():
    print(f"{k:<35} {v['status']:<20} {v.get('reason') or v.get('source','')}")

blocker = (not alive) or handoff or (post_sz < pre_sz) or (final_sz == 0)
print()
if blocker:
    print("PREFLIGHT RESULT: FAIL (blocker detected)")
    sys.exit(1)
else:
    print("PREFLIGHT RESULT: PASS (ready for quick/standard/full run)")
PY
    exit $?
fi

# Normal execution / Resumable suite
backup_state_and_arm_trap

STATE_FILE="${OUT_DIR}/suite-state.json"
python3 - "$PLAN_JSON_STR" "$STATE_FILE" <<'PY'
import json, os, sys
plan = json.loads(sys.argv[1])
state_p = sys.argv[2]
if os.path.isfile(state_p):
    state = json.load(open(state_p))
else:
    state = {"profile": plan["profile"], "seed": plan["seed"], "runs": {}}
    for r in plan["runs"]:
        state["runs"][r["run_id"]] = {"status": "pending", "reason": "", "plan": r}
with open(state_p, "w") as f:
    json.dump(state, f, indent=2)
with open(os.path.join(os.path.dirname(state_p), "plan.json"), "w") as f:
    json.dump(plan, f, indent=2)
PY

TOTAL_RUNS="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["total_runs"])' "$PLAN_JSON_STR")"
RUN_INDEX=0

for idx in $(seq 0 $((TOTAL_RUNS - 1))); do
    RUN_JSON="$(python3 - "$PLAN_JSON_STR" "$idx" <<'PY'
import json, sys
p = json.loads(sys.argv[1])
print(json.dumps(p["runs"][int(sys.argv[2])]))
PY
)"
    RUN_ID="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["run_id"])' "$RUN_JSON")"
    CUR_STATUS="$(python3 - "$STATE_FILE" "$RUN_ID" <<'PY'
import json, sys
st = json.load(open(sys.argv[1]))
print(st["runs"].get(sys.argv[2], {}).get("status", "pending"))
PY
)"
    if [[ "$CUR_STATUS" == "done" ]]; then
        log_info "Skipping already-done run (--resume): ${RUN_ID}"
        continue
    fi

    if [[ $RUN_INDEX -gt 0 && "$COOLDOWN_SEC" -gt 0 ]]; then
        log_info "Cooldown ${COOLDOWN_SEC}s..."
        sleep "$COOLDOWN_SEC"
    fi
    RUN_INDEX=$((RUN_INDEX + 1))

    set +e
    META_RES="$(execute_run "$RUN_JSON")"
    EXEC_RC=$?
    set -e
    log_info "Completed ${RUN_ID} (rc=${EXEC_RC}): ${META_RES}"

    python3 - "$STATE_FILE" "$RUN_ID" "$EXEC_RC" "$META_RES" <<'PY'
import json, sys
st_p, rid, rc, mres = sys.argv[1:]
rc = int(rc)
st = json.load(open(st_p))
if rc != 0:
    st["runs"][rid]["status"] = "failed"
    st["runs"][rid]["reason"] = f"exit_code_{rc}"
elif "META_VALID=true" in mres:
    st["runs"][rid]["status"] = "done"
    st["runs"][rid]["reason"] = ""
else:
    st["runs"][rid]["status"] = "invalid"
    st["runs"][rid]["reason"] = mres
with open(st_p, "w") as f:
    json.dump(st, f, indent=2)
PY
done

log_info "Running analyzer: ${ANALYZER_PY}"
if [[ -f "$ANALYZER_PY" ]]; then
    python3 "$ANALYZER_PY" --suite-dir "$OUT_DIR" --noisy-cpu-pct "$NOISY_CPU_PCT"
else
    log_info "WARN: analyzer missing at ${ANALYZER_PY}"
fi

# Package SHA256SUMS, README-RUN.txt, tar.gz
cat <<EOF > "${OUT_DIR}/README-RUN.txt"
Nativis Linux Evidence Bundle (${STAMP})
Profile: ${PROFILE}
Directory: $(basename "$OUT_DIR")

Files:
  summary.md       - 14-section analysis report (user-visible table, Pareto dominance, baselines, slopes)
  results.csv      - One row per run with derived metrics
  results.json     - Full structured results
  coverage.json    - Captured vs counter_unavailable vs needs_root status per metric
  env.json         - Host hardware, kernel, KDE/Wayland, DRM, FFmpeg environment
  runs/<run_id>/   - Raw per-run sampler.csv, system.csv, gpu-fdinfo.csv, shm.csv, trace-frames.csv, app-stdout.log
EOF

(
    cd "$OUT_DIR"
    find . -maxdepth 3 -type f ! -name "SHA256SUMS" -print0 | sort -z | xargs -0 sha256sum > SHA256SUMS
)
ARCHIVE_PATH="$(dirname "$OUT_DIR")/$(basename "$OUT_DIR").tar.gz"
tar -czf "$ARCHIVE_PATH" -C "$(dirname "$OUT_DIR")" "$(basename "$OUT_DIR")"
log_info "Finished! Summary: ${OUT_DIR}/summary.md | Archive: ${ARCHIVE_PATH}"
