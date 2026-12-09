#!/usr/bin/env bash
set -euo pipefail

# Repeatable interleaved downscale benchmark runner (Prompt A1/A2).
# Never touches /dev/shm/nativis_shm (downscale_bench uses /nativis_bench_shm_<pid>).

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

ROUNDS="${ROUNDS:-5}"
WARMUP_S="${WARMUP_S:-5}"
DURATION_S="${DURATION_S:-30}"
COOLDOWN_S="${COOLDOWN_S:-20}"
TARGET_RES="${TARGET_RES:-1920x1080}"
FEATURES="${FEATURES:-}"
OUT_CSV="${OUT_CSV:-${ROOT_DIR}/bench_downscale_$(date -u +%Y%m%d_%H%M%S).csv}"
BIN_PATH="${BIN_PATH:-}"

usage() {
    cat <<EOF
Usage: $0 [--out FILE.csv] [--rounds N] [--warmup S] [--duration S] [--cooldown S] [--target WxH] [--features FEATS] [--cell LABEL:CLIP:DECODE:MODES]...

Each --cell has format:
  LABEL:CLIP_PATH:DECODE_ENV:MODES_COMMA
Example:
  $0 --cell h264_4k30_sw:clip_4k30_h264.mp4:software:off,auto,cpu \\
     --cell vp9_4k30_vaapi:clip_4k30_vp9.mp4:hardware:off,auto,cpu,gpu
EOF
}

CELLS=()
while [[ $# -gt 0 ]]; do
    case "$1" in
        --out) OUT_CSV="$2"; shift 2 ;;
        --rounds) ROUNDS="$2"; shift 2 ;;
        --warmup) WARMUP_S="$2"; shift 2 ;;
        --duration) DURATION_S="$2"; shift 2 ;;
        --cooldown) COOLDOWN_S="$2"; shift 2 ;;
        --target) TARGET_RES="$2"; shift 2 ;;
        --features) FEATURES="$2"; shift 2 ;;
        --cell) CELLS+=("$2"); shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "Unknown arg: $1" >&2; usage; exit 2 ;;
    esac
done

if [[ ${#CELLS[@]} -eq 0 ]]; then
    echo "Error: at least one --cell is required." >&2
    usage
    exit 2
fi

if [[ -z "$BIN_PATH" ]]; then
    BUILD_ARGS=(build --release -p nativis-plugin-video --example downscale_bench)
    if [[ -n "$FEATURES" ]]; then
        BUILD_ARGS+=(--features "$FEATURES")
    fi
    echo "[bench] Building downscale_bench (${BUILD_ARGS[*]})..." >&2
    cargo "${BUILD_ARGS[@]}" >&2
    BIN_PATH="${ROOT_DIR}/target/release/examples/downscale_bench"
fi

if [[ ! -x "$BIN_PATH" ]]; then
    echo "Error: benchmark binary not executable at $BIN_PATH" >&2
    exit 1
fi

KERNEL_REL="$(uname -r)"
CPU_MODEL="$(lscpu | awk -F: '/Model name:/ {gsub(/^[ \t]+/, "", $2); print $2; exit}')"
CPU_CORES="$(nproc)"
GOVERNOR="$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || echo unknown)"
AC_STATE="unknown"
for ac in /sys/class/power_supply/AC*/online /sys/class/power_supply/ADP*/online; do
    if [[ -r "$ac" ]]; then
        val="$(cat "$ac" 2>/dev/null || echo "")"
        if [[ "$val" == "1" ]]; then
            AC_STATE="AC"
        elif [[ "$val" == "0" ]]; then
            AC_STATE="battery"
        fi
        break
    fi
done
FFMPEG_SYS_VER="$({ ffmpeg -version 2>/dev/null || true; } | awk 'NR==1{line=$0} END{print line}')"
FFMPEG_SYS_VER="${FFMPEG_SYS_VER:-unavailable}"
VAINFO_RAW="$(vainfo 2>&1 || true)"
VAINFO_DRIVER="$(printf '%s\n' "$VAINFO_RAW" | awk '/Driver version:/ {sub(/^[^:]*:[ \t]*/, ""); line=$0} END{print line}')"
VAINFO_API="$(printf '%s\n' "$VAINFO_RAW" | awk '/VA-API version:/ {sub(/^[^:]*:[ \t]*/, ""); line=$0} END{print line}')"
MESA_RPM="$(rpm -q mesa-dri-drivers intel-media-driver 2>/dev/null | tr '\n' ';' || echo unknown)"
GIT_SHA="$(git rev-parse --short HEAD 2>/dev/null || echo unknown)"

mkdir -p "$(dirname "$OUT_CSV")"
{
    echo "# timestamp_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "# git_commit=${GIT_SHA}"
    echo "# features=${FEATURES:-default(system-dynamic)}"
    echo "# kernel=${KERNEL_REL}"
    echo "# cpu_model=${CPU_MODEL} (${CPU_CORES} logical CPUs)"
    echo "# cpu_governor=${GOVERNOR}"
    echo "# power_source=${AC_STATE}"
    echo "# system_ffmpeg=${FFMPEG_SYS_VER}"
    echo "# vainfo_api=${VAINFO_API:-unavailable}"
    echo "# vainfo_driver=${VAINFO_DRIVER:-unavailable}"
    echo "# mesa_ihd_pkg=${MESA_RPM}"
    echo "# warmup_s=${WARMUP_S} duration_s=${DURATION_S} cooldown_s=${COOLDOWN_S} rounds=${ROUNDS} target=${TARGET_RES}"
    "$BIN_PATH" --csv-header
} > "$OUT_CSV"

# Expand all (cell, mode) tasks per round in shuffled order to mitigate thermal/clock drift.
TOTAL_RUNS=0
for r in $(seq 1 "$ROUNDS"); do
    ROUND_TASKS=()
    for cell in "${CELLS[@]}"; do
        IFS=':' read -r label clip decode_env modes_csv <<< "$cell"
        IFS=',' read -ra mode_arr <<< "$modes_csv"
        for mode in "${mode_arr[@]}"; do
            ROUND_TASKS+=("${label}|${clip}|${decode_env}|${mode}")
        done
    done

    # Shuffle tasks within the round
    mapfile -t SHUFFLED < <(printf '%s\n' "${ROUND_TASKS[@]}" | shuf)
    for task in "${SHUFFLED[@]}"; do
        IFS='|' read -r label clip decode_env mode <<< "$task"
        if [[ $TOTAL_RUNS -gt 0 && "$COOLDOWN_S" -gt 0 ]]; then
            echo "[bench] Cooldown ${COOLDOWN_S}s..." >&2
            sleep "$COOLDOWN_S"
        fi
        TOTAL_RUNS=$((TOTAL_RUNS + 1))
        echo "[bench] Round ${r}/${ROUNDS} | ${label} | decode=${decode_env} | downscale=${mode} | target=${TARGET_RES}" >&2
        NATIVIS_DECODE="$decode_env" \
        NATIVIS_VIDEO_DOWNSCALE="$mode" \
        NATIVIS_TARGET_RESOLUTION="$TARGET_RES" \
        "$BIN_PATH" \
            --clip "$clip" \
            --warmup "$WARMUP_S" \
            --duration "$DURATION_S" \
            --round "$r" \
            --label "$label" \
            >> "$OUT_CSV"
    done
done

echo "[bench] Wrote ${TOTAL_RUNS} runs to ${OUT_CSV}" >&2

if command -v python3 >/dev/null 2>&1; then
    python3 - "$OUT_CSV" <<'PY'
import csv, math, statistics, sys
from collections import defaultdict

path = sys.argv[1]
rows = []
with open(path, newline="") as f:
    lines = [ln for ln in f if not ln.startswith("#")]
    reader = csv.DictReader(lines)
    for r in reader:
        rows.append(r)

groups = defaultdict(list)
for r in rows:
    groups[(r["label"], r["downscale_env"], r["active_mode"])].append(r)

def fmt_stat(vals, fmt="{:.2f}"):
    med = statistics.median(vals)
    mn, mx = min(vals), max(vals)
    sd = statistics.stdev(vals) if len(vals) > 1 else 0.0
    return f"{fmt.format(med)} [{fmt.format(mn)}-{fmt.format(mx)}] sd={fmt.format(sd)}"

print("\n=== SUMMARY (median [min-max] sd) ===")
for (label, ds, mode), grp in sorted(groups.items()):
    fps = [float(x["fps_submitted"]) for x in grp]
    drop = [int(x["dropped_frames"]) for x in grp]
    cpu = [float(x["cpu_total_pct"]) for x in grp]
    anon = [int(x["rss_anon_kb"]) / 1024.0 for x in grp]
    shm = [int(x["rss_shmem_kb"]) / 1024.0 for x in grp]
    hwm = [int(x["vm_hwm_kb"]) / 1024.0 for x in grp]
    misses = [int(x["pool_misses"]) for x in grp]
    print(
        f"{label:20s} ds={mode:20s} ({ds:4s}) N={len(grp)} | "
        f"fps={fmt_stat(fps, '{:.1f}')} drop={fmt_stat(drop, '{:.0f}')} | "
        f"cpu_tot%={fmt_stat(cpu, '{:.2f}')} | "
        f"anonMB={fmt_stat(anon, '{:.1f}')} shmMB={fmt_stat(shm, '{:.1f}')} hwmMB={fmt_stat(hwm, '{:.1f}')} | "
        f"misses={fmt_stat(misses, '{:.0f}')}"
    )
PY
fi
