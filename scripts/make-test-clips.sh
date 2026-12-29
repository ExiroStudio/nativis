#!/usr/bin/env bash
# Generates the Nativis evidence codec/resolution/fps test clip set + clips-manifest.json.
# Usage:
#   ./scripts/make-test-clips.sh [--src video4k.mp4] [--out ./clips] [--duration 30] [--skip-existing] [--dry-run]

set -euo pipefail

SRC=""
SRC_EXPLICIT=0
OUT_DIR="clips"
DURATION="30"
FFMPEG_BIN="${FFMPEG_BIN:-ffmpeg}"
FFPROBE_BIN="${FFPROBE_BIN:-ffprobe}"
VAAPI_DEV="${VAAPI_DEV:-}"
SKIP_EXISTING=0
DRY_RUN=0

while [ $# -gt 0 ]; do
    case "$1" in
        --src)
            SRC="${2:-}"
            SRC_EXPLICIT=1
            shift 2
            ;;
        --out)
            OUT_DIR="${2:-}"
            shift 2
            ;;
        --duration)
            DURATION="${2:-}"
            shift 2
            ;;
        --ffmpeg)
            FFMPEG_BIN="${2:-}"
            shift 2
            ;;
        --ffprobe)
            FFPROBE_BIN="${2:-}"
            shift 2
            ;;
        --vaapi-device)
            VAAPI_DEV="${2:-}"
            shift 2
            ;;
        --skip-existing)
            SKIP_EXISTING=1
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        -h|--help)
            sed -n '2,6p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 2
            ;;
    esac
done

USE_FLATPAK_REF=""
mkdir -p "$OUT_DIR"
OUT_DIR="$(readlink -f "$OUT_DIR")"

run_ffmpeg() {
    if [ -n "$USE_FLATPAK_REF" ]; then
        flatpak run --filesystem=host --device=dri --command=ffmpeg "$USE_FLATPAK_REF" -nostdin "$@" </dev/null
    else
        "$FFMPEG_BIN" -nostdin "$@" </dev/null
    fi
}

run_ffprobe() {
    if [ -n "$USE_FLATPAK_REF" ]; then
        flatpak run --filesystem=host --device=dri --command=ffprobe "$USE_FLATPAK_REF" "$@" </dev/null
    else
        "$FFPROBE_BIN" "$@" </dev/null
    fi
}

detect_flatpak_ffmpeg() {
    command -v flatpak >/dev/null 2>&1 || return 1
    local rt
    for rt in $(flatpak list --runtime --columns=ref 2>/dev/null | grep -E '^(org\.kde\.Platform|org\.freedesktop\.Platform)/' || true); do
        if timeout 8 flatpak run --filesystem=host --device=dri --command=ffmpeg "$rt" -nostdin -version </dev/null >/dev/null 2>&1; then
            printf '%s\n' "$rt"
            return 0
        fi
    done
    return 1
}

if ! command -v "$FFMPEG_BIN" >/dev/null 2>&1; then
    USE_FLATPAK_REF="$(detect_flatpak_ffmpeg || true)"
    if [ -z "$USE_FLATPAK_REF" ]; then
        echo "ERROR: ffmpeg binary not found: $FFMPEG_BIN" >&2
        exit 1
    fi
    echo "WARN: '$FFMPEG_BIN' not in PATH; using Flatpak runtime $USE_FLATPAK_REF" >&2
fi
if [ -z "$USE_FLATPAK_REF" ] && ! command -v "$FFPROBE_BIN" >/dev/null 2>&1; then
    echo "ERROR: ffprobe binary not found: $FFPROBE_BIN" >&2
    exit 1
fi
if ! command -v python3 >/dev/null 2>&1; then
    echo "ERROR: python3 is required to write clips-manifest.json" >&2
    exit 1
fi

SOURCE_NOTE=""
can_decode_file() {
    run_ffmpeg -hide_banner -v error -t 0.1 -i "$1" -f null - >/dev/null 2>&1
}

if [ "$SRC_EXPLICIT" -eq 1 ]; then
    if [ ! -f "$SRC" ]; then
        echo "ERROR: --src file does not exist: $SRC" >&2
        exit 1
    fi
    SRC="$(readlink -f "$SRC")"
    if ! can_decode_file "$SRC"; then
        if [ -z "$USE_FLATPAK_REF" ]; then
            FP_REF="$(detect_flatpak_ffmpeg || true)"
            if [ -n "$FP_REF" ] && timeout 10 flatpak run --filesystem=host --device=dri --command=ffmpeg "$FP_REF" -nostdin -hide_banner -v error -t 0.1 -i "$SRC" -f null - </dev/null >/dev/null 2>&1; then
                echo "WARN: host $FFMPEG_BIN cannot decode '$SRC' (missing decoder); switching to Flatpak FFmpeg runtime '$FP_REF'." >&2
                USE_FLATPAK_REF="$FP_REF"
                SOURCE_NOTE="decoded_via_flatpak:$FP_REF"
            fi
        fi
    fi
    if ! can_decode_file "$SRC"; then
        SRC_DIR="$(dirname "$SRC")"
        FALLBACK_SRC=""
        for cand in "${SRC_DIR}/ronova.mp4" "${SRC_DIR}/nativis-sample.webm" "assets/samples/nativis-sample.webm"; do
            if [ -f "$cand" ] && [ "$cand" != "$SRC" ] && can_decode_file "$cand"; then
                FALLBACK_SRC="$cand"
                break
            fi
        done
        if [ -n "$FALLBACK_SRC" ]; then
            echo "WARN: '$SRC' cannot be decoded by host $FFMPEG_BIN; falling back to real 4K source '$FALLBACK_SRC'." >&2
            SOURCE_NOTE="$(basename "$SRC") undecodable by host ffmpeg; used real 4K fallback $(basename "$FALLBACK_SRC")"
            SRC="$FALLBACK_SRC"
        else
            echo "ERROR: $FFMPEG_BIN cannot decode --src '$SRC' (missing decoder) and no fallback source found." >&2
            exit 1
        fi
    fi
else
    if [ -f "video4k.mp4" ]; then
        SRC_CAND="$(readlink -f "video4k.mp4")"
        if can_decode_file "$SRC_CAND"; then
            SRC="$SRC_CAND"
        else
            FP_REF="$(detect_flatpak_ffmpeg || true)"
            if [ -n "$FP_REF" ] && timeout 10 flatpak run --filesystem=host --device=dri --command=ffmpeg "$FP_REF" -nostdin -hide_banner -v error -t 0.1 -i "$SRC_CAND" -f null - </dev/null >/dev/null 2>&1; then
                echo "WARN: host $FFMPEG_BIN cannot decode 'video4k.mp4'; using Flatpak FFmpeg runtime '$FP_REF'." >&2
                USE_FLATPAK_REF="$FP_REF"
                SOURCE_NOTE="decoded_via_flatpak:$FP_REF"
                SRC="$SRC_CAND"
            fi
        fi
    fi
    if [ -z "$SRC" ]; then
        if [ -f "video4k.mp4" ]; then
            echo "WARN: video4k.mp4 cannot be decoded by $FFMPEG_BIN (e.g., stripped distro build lacks HEVC decoder); checking fallback 4K sources..." >&2
            SOURCE_NOTE="video4k.mp4 undecodable by host ffmpeg; used real 4K fallback"
        fi
        for cand in ronova.mp4 assets/samples/nativis-sample.webm; do
            if [ -f "$cand" ] && can_decode_file "$(readlink -f "$cand")"; then
                SRC="$(readlink -f "$cand")"
                echo "WARN: selected fallback source clip: $SRC" >&2
                break
            fi
        done
    fi
fi

if [ -z "$SRC" ] || [ ! -f "$SRC" ]; then
    echo "ERROR: no decodable 4K source video found (pass --src <file> or --ffmpeg <full-build>)" >&2
    exit 1
fi

# Probe source fps
SRC_FPS_RAW="$(run_ffprobe -v error -select_streams v:0 -show_entries stream=avg_frame_rate -of default=nw=1:nk=1 "$SRC" | head -n 1 || echo "30/1")"
SRC_FPS="$(python3 -c '
s = "'"$SRC_FPS_RAW"'"
if "/" in s:
    a, b = s.split("/", 1)
    print(f"{float(a)/float(b):.3f}" if float(b) else "30.000")
else:
    print(f"{float(s):.3f}")
' 2>/dev/null || echo "30.000")"
SRC_FPS_LT_60="$(python3 -c 'print("1" if float("'"$SRC_FPS"'") < 55.0 else "0")')"

if [ -z "$VAAPI_DEV" ]; then
    for dev in /dev/dri/renderD*; do
        if [ -r "$dev" ] && [ -w "$dev" ]; then
            VAAPI_DEV="$dev"
            break
        fi
    done
fi

ENCODERS_TXT="$(run_ffmpeg -hide_banner -encoders 2>/dev/null || true)"
has_encoder() {
    echo "$ENCODERS_TXT" | grep -qE "[[:space:]]$1([[:space:]]|\$)"
}

can_use_vaapi_encoder() {
    local enc="$1"
    [ -n "$VAAPI_DEV" ] || return 1
    has_encoder "$enc" || return 1
    run_ffmpeg -hide_banner -v error -vaapi_device "$VAAPI_DEV" \
        -f lavfi -i "color=c=black:s=256x256:d=0.1" \
        -vf "format=nv12,hwupload" -c:v "$enc" -frames:v 2 -f null - >/dev/null 2>&1
}

H264_ENC=""
H264_MODE=""
if has_encoder "libx264"; then
    H264_ENC="libx264"
    H264_MODE="sw"
elif can_use_vaapi_encoder "h264_vaapi"; then
    H264_ENC="h264_vaapi"
    H264_MODE="vaapi"
fi

HEVC_ENC=""
HEVC_MODE=""
if has_encoder "libx265"; then
    HEVC_ENC="libx265"
    HEVC_MODE="sw"
elif can_use_vaapi_encoder "hevc_vaapi"; then
    HEVC_ENC="hevc_vaapi"
    HEVC_MODE="vaapi"
fi

VP9_ENC=""
if has_encoder "libvpx-vp9"; then
    VP9_ENC="libvpx-vp9"
fi

AV1_ENC=""
if has_encoder "libsvtav1"; then
    AV1_ENC="libsvtav1"
elif has_encoder "libaom-av1"; then
    AV1_ENC="libaom-av1"
fi

VAAPI_PROFILES=""
if command -v vainfo >/dev/null 2>&1; then
    VAAPI_PROFILES="$(vainfo 2>/dev/null || true)"
fi

mkdir -p "$OUT_DIR"
MANIFEST_TMP_JSON="$OUT_DIR/.manifest_records.jsonl"
SKIPPED_TMP_JSON="$OUT_DIR/.manifest_skipped.jsonl"
: > "$MANIFEST_TMP_JSON"
: > "$SKIPPED_TMP_JSON"

record_skipped() {
    local vid="$1"
    local reason="$2"
    echo "SKIP: $vid -> $reason"
    python3 -c '
import json, sys
print(json.dumps({"variant_id": sys.argv[1], "reason": sys.argv[2]}))
' "$vid" "$reason" >> "$SKIPPED_TMP_JSON"
}

record_variant() {
    local vid="$1"
    local file_name="$2"
    local hw_exp="$3"
    local note="$4"
    local full_path="$OUT_DIR/$file_name"
    local sha=""
    local size_bytes=0
    if [ -f "$full_path" ]; then
        sha="$(sha256sum "$full_path" | awk '{print $1}')"
        size_bytes="$(stat -c %s "$full_path" 2>/dev/null || stat -f %z "$full_path")"
    fi
    local probe_json
    probe_json="$(run_ffprobe -v error -select_streams v:0 -show_entries stream=codec_name,profile,level,pix_fmt,width,height,r_frame_rate,avg_frame_rate,bit_rate,duration -show_entries format=bit_rate,duration -of json "$full_path" 2>/dev/null || echo '{}')"
    python3 -c '
import json, sys
vid, fname, sha, size_b, hw_exp, note, probe_raw = sys.argv[1:8]
probe = json.loads(probe_raw) if probe_raw else {}
st = (probe.get("streams") or [{}])[0]
fmt = probe.get("format") or {}
fps_str = st.get("avg_frame_rate") or st.get("r_frame_rate") or "0/1"
fps_val = 0.0
if "/" in fps_str:
    a, b = fps_str.split("/", 1)
    if float(b) != 0:
        fps_val = round(float(a) / float(b), 3)
bitrate = int(st.get("bit_rate") or fmt.get("bit_rate") or 0)
duration = float(st.get("duration") or fmt.get("duration") or 0.0)
print(json.dumps({
    "variant_id": vid,
    "file": fname,
    "codec_name": st.get("codec_name", "unknown"),
    "profile": st.get("profile", "unknown"),
    "level": st.get("level"),
    "pix_fmt": st.get("pix_fmt", "unknown"),
    "width": st.get("width", 0),
    "height": st.get("height", 0),
    "fps": fps_val,
    "r_frame_rate": st.get("r_frame_rate", ""),
    "bitrate": bitrate,
    "duration": round(duration, 3),
    "size_bytes": int(size_b),
    "sha256": sha,
    "hw_decode_expected": hw_exp,
    "notes": note,
}))
' "$vid" "$file_name" "$sha" "$size_bytes" "$hw_exp" "$note" "$probe_json" >> "$MANIFEST_TMP_JSON"
}

encode_variant() {
    local vid="$1"
    local fname="$2"
    local codec_kind="$3" # h264 | hevc | vp9 | av1
    local w="$4"
    local h="$5"
    local fps="$6"
    local bits="$7"       # 8 | 10
    local hw_exp="$8"

    local out_path="$OUT_DIR/$fname"
    local note=""
    if [ "$fps" = "60" ] && [ "$SRC_FPS_LT_60" = "1" ]; then
        note="duplicate_frame_from_${SRC_FPS}fps_source"
    fi

    if [ "$DRY_RUN" -eq 1 ]; then
        echo "PLAN: $vid -> $fname (${w}x${h}@${fps} ${bits}bit, kind=$codec_kind, note=${note:-none})"
        return 0
    fi

    if [ "$SKIP_EXISTING" -eq 1 ] && [ -s "$out_path" ]; then
        echo "REUSE: $fname"
        record_variant "$vid" "$fname" "$hw_exp" "$note"
        return 0
    fi

    case "$codec_kind" in
        h264)
            if [ -z "$H264_ENC" ]; then
                record_skipped "$vid" "Neither libx264 nor working h264_vaapi encoder available"
                return 0
            fi
            echo "ENCODE: $fname via $H264_ENC ..."
            if [ "$H264_MODE" = "sw" ]; then
                run_ffmpeg -y -hide_banner -v warning -t "$DURATION" -i "$SRC" \
                    -an -vf "fps=${fps},scale=${w}:${h}:flags=lanczos,format=yuv420p" \
                    -c:v libx264 -preset medium -crf 19 -pix_fmt yuv420p \
                    -movflags +faststart "$out_path"
            else
                run_ffmpeg -y -hide_banner -v warning -vaapi_device "$VAAPI_DEV" \
                    -t "$DURATION" -i "$SRC" \
                    -an -vf "fps=${fps},scale=${w}:${h}:flags=lanczos,format=nv12,hwupload" \
                    -c:v h264_vaapi -qp 20 -movflags +faststart "$out_path"
            fi
            ;;
        hevc)
            if [ -z "$HEVC_ENC" ]; then
                record_skipped "$vid" "Neither libx265 nor working hevc_vaapi encoder available"
                return 0
            fi
            echo "ENCODE: $fname via $HEVC_ENC (${bits}-bit) ..."
            if [ "$HEVC_MODE" = "sw" ]; then
                local pfmt="yuv420p"
                [ "$bits" = "10" ] && pfmt="yuv420p10le"
                run_ffmpeg -y -hide_banner -v warning -t "$DURATION" -i "$SRC" \
                    -an -vf "fps=${fps},scale=${w}:${h}:flags=lanczos,format=${pfmt}" \
                    -c:v libx265 -preset medium -crf 21 -tag:v hvc1 \
                    -movflags +faststart "$out_path"
            else
                local vfmt="nv12"
                [ "$bits" = "10" ] && vfmt="p010le"
                run_ffmpeg -y -hide_banner -v warning -vaapi_device "$VAAPI_DEV" \
                    -t "$DURATION" -i "$SRC" \
                    -an -vf "fps=${fps},scale=${w}:${h}:flags=lanczos,format=${vfmt},hwupload" \
                    -c:v hevc_vaapi -qp 22 -tag:v hvc1 -movflags +faststart "$out_path"
            fi
            ;;
        vp9)
            if [ -z "$VP9_ENC" ]; then
                record_skipped "$vid" "libvpx-vp9 encoder missing from ffmpeg -encoders"
                return 0
            fi
            echo "ENCODE: $fname via $VP9_ENC ..."
            run_ffmpeg -y -hide_banner -v warning -t "$DURATION" -i "$SRC" \
                -an -vf "fps=${fps},scale=${w}:${h}:flags=lanczos,format=yuv420p" \
                -c:v libvpx-vp9 -b:v 10M -crf 26 -deadline good -cpu-used 4 -row-mt 1 \
                -movflags +faststart "$out_path"
            ;;
        av1)
            if [ -z "$AV1_ENC" ]; then
                record_skipped "$vid" "Neither libsvtav1 nor libaom-av1 encoder available"
                return 0
            fi
            echo "ENCODE: $fname via $AV1_ENC ..."
            if [ "$AV1_ENC" = "libsvtav1" ]; then
                run_ffmpeg -y -hide_banner -v warning -t "$DURATION" -i "$SRC" \
                    -an -vf "fps=${fps},scale=${w}:${h}:flags=lanczos,format=yuv420p" \
                    -c:v libsvtav1 -preset 8 -crf 30 -movflags +faststart "$out_path"
            else
                run_ffmpeg -y -hide_banner -v warning -t "$DURATION" -i "$SRC" \
                    -an -vf "fps=${fps},scale=${w}:${h}:flags=lanczos,format=yuv420p" \
                    -c:v libaom-av1 -cpu-used 6 -crf 30 -row-mt 1 -movflags +faststart "$out_path"
            fi
            ;;
    esac

    record_variant "$vid" "$fname" "$hw_exp" "$note"
}

encode_variant "h264_4k30"         "h264_4k30.mp4"         h264 3840 2160 30 8  "true"
encode_variant "h264_1080p30"      "h264_1080p30.mp4"      h264 1920 1080 30 8  "true"
encode_variant "h264_1080p60"      "h264_1080p60.mp4"      h264 1920 1080 60 8  "true"
encode_variant "hevc_4k30_8bit"    "hevc_4k30_8bit.mp4"    hevc 3840 2160 30 8  "true"
encode_variant "hevc_4k30_10bit"   "hevc_4k30_10bit.mp4"   hevc 3840 2160 30 10 "unknown"
encode_variant "hevc_1080p60_10bit" "hevc_1080p60_10bit.mp4" hevc 1920 1080 60 10 "unknown"
encode_variant "vp9_4k30"          "vp9_4k30.mp4"          vp9  3840 2160 30 8  "unknown"
AV1_HW="unknown"
if echo "$VAAPI_PROFILES" | grep -q "VAProfileAV1.*VAEntrypointVLD"; then
    AV1_HW="linux_vaapi_supported"
fi
encode_variant "av1_4k30"          "av1_4k30.mp4"          av1  3840 2160 30 8  "$AV1_HW"

if [ "$DRY_RUN" -eq 0 ]; then
    python3 -c '
import datetime, json, sys
clips_path, skipped_path, out_manifest, src, src_fps, dur, src_note = sys.argv[1:9]
clips = [json.loads(line) for line in open(clips_path) if line.strip()]
skipped = [json.loads(line) for line in open(skipped_path) if line.strip()]
doc = {
    "schema_version": 1,
    "generated_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    "source_file": src,
    "source_fps": float(src_fps),
    "source_note": src_note,
    "target_duration_sec": int(dur),
    "clips": clips,
    "skipped": skipped,
}
with open(out_manifest, "w") as f:
    json.dump(doc, f, indent=2)
    f.write("\n")
' "$MANIFEST_TMP_JSON" "$SKIPPED_TMP_JSON" "$OUT_DIR/clips-manifest.json" "$SRC" "$SRC_FPS" "$DURATION" "$SOURCE_NOTE"
    rm -f "$MANIFEST_TMP_JSON" "$SKIPPED_TMP_JSON"
    echo "Wrote $OUT_DIR/clips-manifest.json"
fi
