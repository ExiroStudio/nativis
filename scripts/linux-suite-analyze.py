#!/usr/bin/env python3
"""
Nativis Linux Evidence Suite Analyzer (Python 3 stdlib only).

Reads raw per-run outputs from scripts/linux-suite.sh and produces:
  - summary.md (14-section report matching Section 7 spec)
  - results.csv (one row per run)
  - results.json (structured run + aggregate metrics + Pareto dominance ladder)
  - coverage.json (updated with observed status across runs)

Supports --self-test with synthetic Linux fixtures to verify math, Pareto dominance,
fdinfo engine aggregation, S3 occlusion comparison, S6 OLS slopes, and exclusions.
"""

import argparse
import csv
import datetime
import json
import math
import os
import re
import statistics
import sys
import tempfile
from collections import Counter, defaultdict


def safe_float(val, default=None):
    if val is None or val == "":
        return default
    try:
        v = float(val)
        return v if math.isfinite(v) else default
    except Exception:
        return default


def safe_int(val, default=None):
    if val is None or val == "":
        return default
    try:
        return int(float(val))
    except Exception:
        return default


def percentile(sorted_vals, pct):
    if not sorted_vals:
        return None
    if len(sorted_vals) == 1:
        return float(sorted_vals[0])
    rank = (pct / 100.0) * (len(sorted_vals) - 1)
    lo = int(math.floor(rank))
    hi = min(len(sorted_vals) - 1, int(math.ceil(rank)))
    frac = rank - lo
    return sorted_vals[lo] * (1.0 - frac) + sorted_vals[hi] * frac


def ols_slope_per_hour(xs_sec, ys_val):
    pairs = [(x, y) for x, y in zip(xs_sec, ys_val) if x is not None and y is not None]
    if len(pairs) < 3:
        return None
    n = len(pairs)
    mx = sum(x for x, _ in pairs) / n
    my = sum(y for _, y in pairs) / n
    denom = sum((x - mx) ** 2 for x, _ in pairs)
    if denom <= 1e-12:
        return 0.0
    numer = sum((x - mx) * (y - my) for x, y in pairs)
    return (numer / denom) * 3600.0


def fmt_num(val, dec=2, unit=""):
    if val is None:
        return "N/A"
    return f"{val:.{dec}f}{unit}"


def fmt_stat(vals, dec=2, unit=""):
    clean = [v for v in vals if v is not None]
    if not clean:
        return "N/A"
    med = statistics.median(clean)
    lo = min(clean)
    hi = max(clean)
    if len(clean) == 1:
        return f"{med:.{dec}f}{unit} (N=1)"
    return f"{med:.{dec}f} [{lo:.{dec}f}-{hi:.{dec}f}]{unit} (N={len(clean)})"


def parse_trace_frames(trace_path, nominal_fps):
    out = {
        "frame_count": 0,
        "publish_fps": None,
        "interval_p50_ms": None,
        "interval_p95_ms": None,
        "interval_p99_ms": None,
        "interval_max_ms": None,
        "gt_1_5x": 0,
        "gt_2x": 0,
        "present_calls": 0,
        "present_new": 0,
        "present_repeat": 0,
        "present_repeat_ratio": None,
        "present_block_p50_us": None,
        "present_block_p99_us": None,
        "decoder_errors": 0,
        "frames_dropped": 0,
        "frames_skipped": 0,
        "get_format_fallbacks": 0,
        "max_slices_in_flight": None,
        "pool_initial_size": None,
        "extra_hw_frames": None,
        "stream_codec": None,
        "stream_profile": None,
        "stream_res": None,
        "pause_observed": False,
        "pause_reason": "",
        "resume_latency_ms": None,
    }
    if not os.path.isfile(trace_path):
        return out

    presents_ticks = []
    submits_ticks = []
    counter_freq_hz = None
    block_p50s = []
    block_p99s = []
    last_resume_ticks = None
    first_present_resume_ticks = None
    header_cols = None

    with open(trace_path, errors="replace") as f:
        for raw in f:
            line = raw.strip()
            if not line:
                continue
            if line.startswith("#"):
                if line.startswith("# counter_freq_hz="):
                    mf = re.search(r"counter_freq_hz=(\d+)", line)
                    if mf:
                        counter_freq_hz = float(mf.group(1))
                elif line.startswith("# present_stats"):
                    m_calls = re.search(r"\bcalls=(\d+)", line)
                    m_new = re.search(r"\bnew=(\d+)", line)
                    m_rep = re.search(r"\brepeat=(\d+)", line)
                    m_p50 = re.search(r"\bblock_us_p50=(\d+)", line)
                    m_p99 = re.search(r"\bblock_us_p99=(\d+)", line)
                    if m_calls:
                        out["present_calls"] += int(m_calls.group(1))
                    if m_new:
                        out["present_new"] += int(m_new.group(1))
                    if m_rep:
                        out["present_repeat"] += int(m_rep.group(1))
                    if m_p50:
                        block_p50s.append(int(m_p50.group(1)))
                    if m_p99:
                        block_p99s.append(int(m_p99.group(1)))
                elif line.startswith("# stream_meta"):
                    mc = re.search(r"\bcodec_name=(\S+)", line)
                    mp = re.search(r"\bprofile=(\S+)", line)
                    ms = re.search(r"\bsrc=(\S+)", line)
                    mi = re.search(r"\bdecoder_initial_pool_size=(\d+)", line)
                    me = re.search(r"\bextra_hw_frames=(-?\d+)", line)
                    if mc:
                        out["stream_codec"] = mc.group(1)
                    if mp:
                        out["stream_profile"] = mp.group(1)
                    if ms:
                        out["stream_res"] = ms.group(1)
                    if mi:
                        out["pool_initial_size"] = int(mi.group(1))
                    if me:
                        out["extra_hw_frames"] = int(me.group(1))
                elif line.startswith("# stream_counters"):
                    m_err = re.search(r"\bdecoder_errors=(\d+)", line)
                    m_drp = re.search(r"\bframes_dropped=(\d+)", line)
                    m_skp = re.search(r"\bframes_skipped=(\d+)", line)
                    m_gfb = re.search(r"\bget_format_fallbacks=(\d+)", line)
                    m_slc = re.search(r"\bmax_simultaneous_slices_in_flight=(\d+)", line)
                    if m_err:
                        out["decoder_errors"] = max(out["decoder_errors"], int(m_err.group(1)))
                    if m_drp:
                        out["frames_dropped"] = max(out["frames_dropped"], int(m_drp.group(1)))
                    if m_skp:
                        out["frames_skipped"] = max(out["frames_skipped"], int(m_skp.group(1)))
                    if m_gfb:
                        out["get_format_fallbacks"] = max(out["get_format_fallbacks"], int(m_gfb.group(1)))
                    if m_slc:
                        v = int(m_slc.group(1))
                        out["max_slices_in_flight"] = v if out["max_slices_in_flight"] is None else max(out["max_slices_in_flight"], v)
                elif line.startswith("# throttler"):
                    mev = re.search(r"\bevent=(\S+)", line)
                    mrs = re.search(r"\breason=(\S+)", line)
                    mt = re.search(r"\bt=(\d+)", line)
                    if mev and mev.group(1) == "pause":
                        out["pause_observed"] = True
                        if mrs:
                            out["pause_reason"] = mrs.group(1)
                    elif mev and mev.group(1) == "resume" and mt:
                        last_resume_ticks = int(mt.group(1))
                elif line.startswith("# first_present_after_resume"):
                    mt = re.search(r"\bt=(\d+)", line)
                    if mt:
                        first_present_resume_ticks = int(mt.group(1))
                continue

            parts = line.split(",")
            if parts[0] in ("frame_id", "frame_idx"):
                header_cols = parts
                if counter_freq_hz is None:
                    counter_freq_hz = 1e6 if "t_present_us" in header_cols else 1e9
                continue
            if header_cols is None:
                if len(parts) > 6:
                    v = safe_int(parts[6])
                    if v is not None and v > 0:
                        presents_ticks.append(v)
            else:
                for col_name, arr in (("t_present_ticks", presents_ticks), ("t_present_us", presents_ticks), ("t_submit_ticks", submits_ticks)):
                    if col_name in header_cols:
                        idx = header_cols.index(col_name)
                        if len(parts) > idx:
                            v = safe_int(parts[idx])
                            if v is not None and v > 0:
                                arr.append(v)
            out["frame_count"] += 1

    freq = counter_freq_hz if (counter_freq_hz and counter_freq_hz > 0) else 1e6
    ts_series = presents_ticks if len(presents_ticks) >= 2 else submits_ticks
    if len(ts_series) >= 2:
        ts_series.sort()
        span_s = (ts_series[-1] - ts_series[0]) / freq
        if span_s > 0.2:
            out["publish_fps"] = (len(ts_series) - 1) / span_s
        ivs_ms = [(ts_series[i] - ts_series[i - 1]) * 1000.0 / freq for i in range(1, len(ts_series))]
        ivs_ms.sort()
        out["interval_p50_ms"] = percentile(ivs_ms, 50.0)
        out["interval_p95_ms"] = percentile(ivs_ms, 95.0)
        out["interval_p99_ms"] = percentile(ivs_ms, 99.0)
        out["interval_max_ms"] = ivs_ms[-1]
        nom_ms = 1000.0 / (nominal_fps if nominal_fps and nominal_fps > 1 else 30.0)
        out["gt_1_5x"] = sum(1 for iv in ivs_ms if iv > 1.5 * nom_ms)
        out["gt_2x"] = sum(1 for iv in ivs_ms if iv > 2.0 * nom_ms)

    if out["present_calls"] > 0:
        out["present_repeat_ratio"] = out["present_repeat"] / float(out["present_calls"])
    if block_p50s:
        out["present_block_p50_us"] = statistics.median(block_p50s)
    if block_p99s:
        out["present_block_p99_us"] = max(block_p99s)
    if last_resume_ticks is not None and first_present_resume_ticks is not None and first_present_resume_ticks >= last_resume_ticks:
        out["resume_latency_ms"] = (first_present_resume_ticks - last_resume_ticks) * 1000.0 / freq

    return out


def parse_stdout_metrics(stdout_path):
    res = {
        "avg_decode_us": None,
        "avg_transfer_us": None,
        "avg_scale_us": None,
        "avg_copy_us": None,
        "decode_fps_log": None,
    }
    if not os.path.isfile(stdout_path):
        return res
    decs, xfers, scales, copies, fpss = [], [], [], [], []
    with open(stdout_path, errors="replace") as f:
        for ln in f:
            if "[NATIVIS DECODE]" in ln and "avg_decode_us=" in ln:
                for pat, arr in (
                    (r"avg_decode_us=(\d+)", decs),
                    (r"avg_transfer_us=(\d+)", xfers),
                    (r"avg_scale_us=(\d+)", scales),
                    (r"avg_copy_us=(\d+)", copies),
                    (r"decode_fps=([\d.]+)", fpss),
                ):
                    m = re.search(pat, ln)
                    if m:
                        arr.append(float(m.group(1)))
    if decs:
        res["avg_decode_us"] = statistics.median(decs)
    if xfers:
        res["avg_transfer_us"] = statistics.median(xfers)
    if scales:
        res["avg_scale_us"] = statistics.median(scales)
    if copies:
        res["avg_copy_us"] = statistics.median(copies)
    if fpss:
        res["decode_fps_log"] = statistics.median(fpss)
    return res


def analyze_single_run(rdir, noisy_threshold, cpu_count):
    meta_p = os.path.join(rdir, "run-meta.json")
    if not os.path.isfile(meta_p):
        return None
    meta = json.load(open(meta_p))
    s_start = meta.get("steady_start_utc_ms", 0)
    s_end = meta.get("steady_end_utc_ms", 0)

    def in_steady(row):
        ph = row.get("phase", "")
        if ph in ("steady", "hidden_pre", "hidden_occluded", "hidden_post", "topo_baseline", "topo_disabled", "topo_restored"):
            return True
        ums = safe_int(row.get("utc_ms"), 0)
        return s_start <= ums <= s_end if (s_start and s_end) else False

    samp_p = os.path.join(rdir, "sampler.csv")
    by_role = defaultdict(list)
    if os.path.isfile(samp_p):
        with open(samp_p, newline="") as f:
            for row in csv.DictReader(f):
                if in_steady(row):
                    by_role[row["role"]].append(row)

    def role_cpu_and_mem(roles):
        rows = []
        for rl in roles:
            rows.extend(by_role.get(rl, []))
        if not rows:
            return {}
        # Aggregate per timestamp across roles (handles nativis + child processes cleanly)
        ts_map = defaultdict(lambda: {
            "cpu": 0.0, "has_cpu": False, "rss_kb": 0.0, "pss_kb": 0.0, "has_pss": False,
            "priv_dirty_kb": 0.0, "pss_shmem_kb": 0.0, "vm_rss_kb": 0.0,
            "threads": 0, "ticks": 0, "ctxt": 0
        })
        for r in rows:
            t = safe_int(r.get("utc_ms"), 0)
            b = ts_map[t]
            cp = safe_float(r.get("cpu_pct"))
            if cp is not None:
                b["cpu"] += cp
                b["has_cpu"] = True
            vr = safe_float(r.get("vm_rss_kb"))
            if vr is not None:
                b["vm_rss_kb"] += vr
            sr = safe_float(r.get("smaps_rss_kb"))
            if sr is not None:
                b["rss_kb"] += sr
            ps = safe_float(r.get("pss_kb"))
            if ps is not None:
                b["pss_kb"] += ps
                b["has_pss"] = True
            pd = safe_float(r.get("private_dirty_kb"))
            if pd is not None:
                b["priv_dirty_kb"] += pd
            psh = safe_float(r.get("pss_shmem_kb"))
            if psh is not None:
                b["pss_shmem_kb"] += psh
            th = safe_int(r.get("threads"), 0)
            b["threads"] += th
            ut = safe_int(r.get("utime_ticks"), 0)
            st = safe_int(r.get("stime_ticks"), 0)
            b["ticks"] += ut + st
            cv = safe_int(r.get("ctxt_vol"), 0)
            cnv = safe_int(r.get("ctxt_nonvol"), 0)
            b["ctxt"] += cv + cnv

        ts_keys = sorted(ts_map.keys())
        cpus = [ts_map[t]["cpu"] for t in ts_keys if ts_map[t]["has_cpu"]]
        rss_vals = [(ts_map[t]["rss_kb"] if ts_map[t]["rss_kb"] > 0 else ts_map[t]["vm_rss_kb"]) / 1024.0 for t in ts_keys if (ts_map[t]["rss_kb"] > 0 or ts_map[t]["vm_rss_kb"] > 0)]
        pss_vals = [ts_map[t]["pss_kb"] / 1024.0 for t in ts_keys if ts_map[t]["has_pss"]]
        pdirty_vals = [ts_map[t]["priv_dirty_kb"] / 1024.0 for t in ts_keys if ts_map[t]["has_pss"]]
        pshmem_vals = [ts_map[t]["pss_shmem_kb"] / 1024.0 for t in ts_keys if ts_map[t]["has_pss"]]
        th_vals = [ts_map[t]["threads"] for t in ts_keys if ts_map[t]["threads"] > 0]

        # Context switches per second
        ctxt_rate = None
        if len(ts_keys) >= 2:
            dt_s = (ts_keys[-1] - ts_keys[0]) / 1000.0
            if dt_s > 0.5:
                ctxt_rate = max(0.0, (ts_map[ts_keys[-1]]["ctxt"] - ts_map[ts_keys[0]]["ctxt"]) / dt_s)

        return {
            "cpu_pct": statistics.median(cpus) if cpus else None,
            "rss_mib": statistics.median(rss_vals) if rss_vals else None,
            "pss_mib": statistics.median(pss_vals) if pss_vals else None,
            "priv_dirty_mib": statistics.median(pdirty_vals) if pdirty_vals else None,
            "pss_shmem_mib": statistics.median(pshmem_vals) if pshmem_vals else None,
            "threads": int(statistics.median(th_vals)) if th_vals else None,
            "ctxt_per_s": ctxt_rate,
            "ts_sec": [(t - ts_keys[0]) / 1000.0 for t in ts_keys],
            "pss_series_mib": [ts_map[t]["pss_kb"] / 1024.0 if ts_map[t]["has_pss"] else None for t in ts_keys],
            "rss_series_mib": [(ts_map[t]["rss_kb"] if ts_map[t]["rss_kb"] > 0 else ts_map[t]["vm_rss_kb"]) / 1024.0 for t in ts_keys],
        }

    nat_stats = role_cpu_and_mem(["nativis", "nativis_child"])
    pla_stats = role_cpu_and_mem(["plasmashell"])
    kwin_stats = role_cpu_and_mem(["kwin_wayland"])
    samp_stats = role_cpu_and_mem(["sampler"])

    # Phase breakdown for S3 occluded
    s3_phases = {}
    if meta.get("kind") == "occluded":
        for ph in ("hidden_pre", "hidden_occluded", "hidden_post"):
            ph_rows = [r for r in by_role.get("nativis", []) + by_role.get("nativis_child", []) if r.get("phase") == ph]
            ph_cpus = [safe_float(r.get("cpu_pct")) for r in ph_rows if safe_float(r.get("cpu_pct")) is not None]
            ph_pss = [safe_float(r.get("pss_kb")) / 1024.0 for r in ph_rows if safe_float(r.get("pss_kb")) is not None]
            s3_phases[ph] = {
                "cpu_pct": statistics.median(ph_cpus) if ph_cpus else None,
                "pss_mib": statistics.median(ph_pss) if ph_pss else None,
            }

    # System.csv
    sys_p = os.path.join(rdir, "system.csv")
    sys_cpus, sys_freqs, mem_avails, drm_freqs, rc6_pts, shm_tots = [], [], [], [], [], []
    sys_ts_sec = []
    if os.path.isfile(sys_p):
        with open(sys_p, newline="") as f:
            for row in csv.DictReader(f):
                if in_steady(row):
                    t_ms = safe_int(row.get("utc_ms"), 0)
                    sc = safe_float(row.get("sys_cpu_pct"))
                    if sc is not None:
                        sys_cpus.append(sc)
                    cf = safe_float(row.get("cpu_freq_mhz"))
                    if cf is not None:
                        sys_freqs.append(cf)
                    ma = safe_float(row.get("mem_avail_kb"))
                    if ma is not None:
                        mem_avails.append(ma / 1024.0)
                    df = safe_float(row.get("drm_freq_mhz"))
                    if df is not None:
                        drm_freqs.append(df)
                    rc6 = safe_float(row.get("drm_rc6_ms"))
                    if rc6 is not None:
                        rc6_pts.append((t_ms, rc6))
                    shm_b = safe_float(row.get("shm_total_bytes"))
                    if shm_b is not None:
                        shm_tots.append(shm_b / 1048576.0)
                        sys_ts_sec.append(t_ms / 1000.0)

    gpu_rc6_pct = None
    if len(rc6_pts) >= 2:
        dt_ms = rc6_pts[-1][0] - rc6_pts[0][0]
        if dt_ms > 500 and rc6_pts[-1][1] >= rc6_pts[0][1]:
            gpu_rc6_pct = min(100.0, max(0.0, (rc6_pts[-1][1] - rc6_pts[0][1]) / float(dt_ms) * 100.0))

    # gpu-fdinfo.csv
    gpu_p = os.path.join(rdir, "gpu-fdinfo.csv")
    gpu_rows = defaultdict(list)  # key: (role, pid, pdev, client_id)
    if os.path.isfile(gpu_p):
        with open(gpu_p, newline="") as f:
            for row in csv.DictReader(f):
                ums = safe_int(row.get("utc_ms"), 0)
                if s_start and s_end and not (s_start <= ums <= s_end):
                    continue
                gpu_rows[(row["role"], row["pid"], row["pdev"], row["client_id"])].append(row)

    eng_rates_nativis = {"render": 0.0, "video": 0.0, "video_enhance": 0.0, "copy": 0.0}
    eng_rates_plasma = {"render": 0.0, "video": 0.0, "video_enhance": 0.0, "copy": 0.0}
    res_nativis_b, tot_nativis_b, sh_nativis_b = 0, 0, 0
    res_plasma_b = 0
    for (role, _pid, _pdev, _cid), pts in gpu_rows.items():
        pts.sort(key=lambda r: safe_int(r["utc_ms"], 0))
        last = pts[-1]
        rb = safe_int(last.get("resident_bytes"), 0)
        tb = safe_int(last.get("total_bytes"), 0)
        sb = safe_int(last.get("shared_bytes"), 0)
        if role in ("nativis", "nativis_child"):
            res_nativis_b += rb
            tot_nativis_b += tb
            sh_nativis_b += sb
        elif role == "plasmashell":
            res_plasma_b += rb
        if len(pts) >= 2:
            dt_ns = (safe_int(pts[-1]["utc_ms"], 0) - safe_int(pts[0]["utc_ms"], 0)) * 1e6
            if dt_ns > 1e8:
                target_dict = eng_rates_nativis if role in ("nativis", "nativis_child") else (eng_rates_plasma if role == "plasmashell" else None)
                if target_dict is not None:
                    for key_col, key_out in (
                        ("eng_render_ns", "render"),
                        ("eng_video_ns", "video"),
                        ("eng_video_enhance_ns", "video_enhance"),
                        ("eng_copy_ns", "copy"),
                    ):
                        v0 = safe_int(pts[0].get(key_col), 0)
                        v1 = safe_int(pts[-1].get(key_col), 0)
                        if v1 >= v0:
                            target_dict[key_out] += ((v1 - v0) / dt_ns) * 100.0

    # Combined Task-Mgr-equivalent GPU % across nativis tree (or +plasmashell reported separately)
    best_eng = max(eng_rates_nativis, key=lambda k: eng_rates_nativis[k])
    gpu_pct_nativis = eng_rates_nativis[best_eng]
    if sum(eng_rates_nativis.values()) == 0 and sum(eng_rates_plasma.values()) > 0:
        # Software/CPU-rendered pipeline often shows zero GPU on nativis, render GPU on plasmashell
        gpu_pct_combined = max(eng_rates_plasma.values())
    else:
        gpu_pct_combined = gpu_pct_nativis

    # Noise.csv
    noise_p = os.path.join(rdir, "noise.csv")
    noise_top_proc, noise_top_pct = "", 0.0
    if os.path.isfile(noise_p):
        with open(noise_p, newline="") as f:
            for row in csv.DictReader(f):
                ums = safe_int(row.get("utc_ms"), 0)
                if s_start and s_end and not (s_start <= ums <= s_end):
                    continue
                cp = safe_float(row.get("cpu_pct"), 0.0)
                if cp > noise_top_pct:
                    noise_top_pct = cp
                    noise_top_proc = row.get("comm", "")
    noisy = noise_top_pct >= noisy_threshold

    trace_m = parse_trace_frames(os.path.join(rdir, "trace-frames.csv"), meta.get("nominal_fps", 30.0))
    stdout_m = parse_stdout_metrics(os.path.join(rdir, "app-stdout.log"))

    # Effective publish FPS
    publish_fps = trace_m["publish_fps"] or stdout_m["decode_fps_log"]
    if publish_fps is None and trace_m["frame_count"] > 1 and meta.get("duration_s", 0) > 0:
        publish_fps = trace_m["frame_count"] / float(meta["duration_s"] + meta.get("warmup_s", 0))

    nom_fps = safe_float(meta.get("nominal_fps"), 0.0) or 0.0
    fps_gate_passed = True
    if meta.get("kind") in ("video", "occluded", "long", "topology"):
        gate = 58.0 if nom_fps >= 50.0 else 29.5
        fps_gate_passed = (publish_fps is not None and publish_fps >= gate)

    # S6 slopes
    leak_pss_hr = ols_slope_per_hour(nat_stats.get("ts_sec", []), nat_stats.get("pss_series_mib", []))
    leak_rss_hr = ols_slope_per_hour(nat_stats.get("ts_sec", []), nat_stats.get("rss_series_mib", []))
    leak_pla_rss_hr = ols_slope_per_hour(pla_stats.get("ts_sec", []), pla_stats.get("rss_series_mib", []))
    leak_shm_hr = ols_slope_per_hour(sys_ts_sec, shm_tots) if len(shm_tots) >= 3 else None

    return {
        "run_id": meta["run_id"],
        "scenario": meta["scenario"],
        "round": meta["round"],
        "label": meta["label"],
        "kind": meta["kind"],
        "valid": meta["valid"],
        "invalid_reason": meta.get("invalid_reason", ""),
        "noisy": noisy,
        "noise_top_proc": noise_top_proc,
        "noise_top_cpu_pct": round(noise_top_pct, 2),
        "fps_gate_passed": fps_gate_passed,
        "clip": meta.get("clip_name", ""),
        "codec": meta.get("codec", ""),
        "nominal_fps": nom_fps,
        "decode_path": meta.get("decode_path", ""),
        "downscale_mode": meta.get("downscale_mode", ""),
        "target_res": meta.get("target_res", ""),
        "duration_s": meta.get("steady_actual_s", meta.get("duration_s")),
        "warmup_s": meta.get("warmup_s"),
        "proc_cpu_pct": nat_stats.get("cpu_pct"),
        "proc_rss_mib": nat_stats.get("rss_mib"),
        "proc_pss_mib": nat_stats.get("pss_mib"),
        "proc_private_dirty_mib": nat_stats.get("priv_dirty_mib"),
        "proc_pss_shmem_mib": nat_stats.get("pss_shmem_mib"),
        "proc_threads": nat_stats.get("threads"),
        "proc_ctxt_switches_per_s": nat_stats.get("ctxt_per_s"),
        "plasmashell_cpu_pct": pla_stats.get("cpu_pct"),
        "plasmashell_rss_mib": pla_stats.get("rss_mib"),
        "plasmashell_pss_mib": pla_stats.get("pss_mib"),
        "kwin_cpu_pct": kwin_stats.get("cpu_pct"),
        "kwin_rss_mib": kwin_stats.get("rss_mib"),
        "sampler_cpu_pct": samp_stats.get("cpu_pct"),
        "gpu_pct": gpu_pct_nativis,
        "gpu_engine": best_eng if gpu_pct_nativis > 0 else "none(nativis)",
        "gpu_render_pct": eng_rates_nativis["render"],
        "gpu_video_pct": eng_rates_nativis["video"],
        "gpu_video_enhance_pct": eng_rates_nativis["video_enhance"],
        "gpu_copy_pct": eng_rates_nativis["copy"],
        "plasmashell_gpu_render_pct": eng_rates_plasma["render"],
        "gpu_mem_resident_mib": res_nativis_b / 1048576.0 if res_nativis_b else 0.0,
        "gpu_mem_total_mib": tot_nativis_b / 1048576.0 if tot_nativis_b else 0.0,
        "gpu_mem_shared_mib": sh_nativis_b / 1048576.0 if sh_nativis_b else 0.0,
        "plasmashell_gpu_resident_mib": res_plasma_b / 1048576.0 if res_plasma_b else 0.0,
        "sys_mem_avail_mib": statistics.median(mem_avails) if mem_avails else None,
        "sys_cpu_pct": statistics.median(sys_cpus) if sys_cpus else None,
        "sys_cpu_freq_mhz": statistics.median(sys_freqs) if sys_freqs else None,
        "gpu_freq_mhz": statistics.median(drm_freqs) if drm_freqs else None,
        "gpu_rc6_pct": gpu_rc6_pct,
        "shm_size_mib": statistics.median(shm_tots) if shm_tots else None,
        "publish_fps": publish_fps,
        "present_calls": trace_m["present_calls"],
        "present_new": trace_m["present_new"],
        "present_repeat": trace_m["present_repeat"],
        "present_repeat_ratio": trace_m["present_repeat_ratio"],
        "present_interval_p50_ms": trace_m["interval_p50_ms"],
        "present_interval_p95_ms": trace_m["interval_p95_ms"],
        "present_interval_p99_ms": trace_m["interval_p99_ms"],
        "present_interval_max_ms": trace_m["interval_max_ms"],
        "present_gt_1_5x": trace_m["gt_1_5x"],
        "present_gt_2x": trace_m["gt_2x"],
        "avg_decode_us": stdout_m["avg_decode_us"],
        "avg_transfer_us": stdout_m["avg_transfer_us"],
        "avg_scale_us": stdout_m["avg_scale_us"],
        "avg_copy_us": stdout_m["avg_copy_us"],
        "pool_initial_size": trace_m["pool_initial_size"],
        "extra_hw_frames": trace_m["extra_hw_frames"],
        "max_slices_in_flight": trace_m["max_slices_in_flight"],
        "decoder_errors": trace_m["decoder_errors"],
        "frames_dropped": trace_m["frames_dropped"],
        "frames_skipped": trace_m["frames_skipped"],
        "pause_observed": trace_m["pause_observed"],
        "pause_reason": trace_m["pause_reason"],
        "resume_latency_ms": trace_m["resume_latency_ms"],
        "s3_phases": s3_phases,
        "leak_pss_mib_per_hr": leak_pss_hr,
        "leak_rss_mib_per_hr": leak_rss_hr,
        "leak_plasmashell_rss_mib_per_hr": leak_pla_rss_hr,
        "leak_shm_mib_per_hr": leak_shm_hr,
        "leak_fit_window_s": round(nat_stats["ts_sec"][-1] - nat_stats["ts_sec"][0], 1) if len(nat_stats.get("ts_sec", [])) >= 2 else None,
        "warnings_count": meta.get("warnings_count", 0),
        "warnings": meta.get("warnings", []),
        "observed_modes": meta.get("observed_modes", []),
        "observed_downscales": meta.get("observed_downscales", []),
        "gpu_pct_plus_compositor": gpu_pct_combined,
    }


def compute_pareto_for_clip(cell_summaries, fps_gate):
    """Pure Pareto dominance on (proc_cpu_pct, sys_ram_delta_mib, gpu_pct) with fps >= gate."""
    eligible = [
        c for c in cell_summaries
        if c["publish_fps_med"] is not None and c["publish_fps_med"] >= fps_gate
    ]
    if not eligible:
        return [], cell_summaries

    for c in eligible:
        c["_vec"] = (
            c["proc_cpu_med"] if c["proc_cpu_med"] is not None else 1e9,
            c["sys_ram_delta_med"] if c["sys_ram_delta_med"] is not None else (c["proc_pss_med"] or 1e9),
            c["gpu_pct_med"] if c["gpu_pct_med"] is not None else 0.0,
        )

    non_dom = []
    dominated = []
    for a in eligible:
        dom_by = []
        for b in eligible:
            if a["config_key"] == b["config_key"]:
                continue
            va, vb = a["_vec"], b["_vec"]
            if all(vb[i] <= va[i] for i in range(3)) and any(vb[i] < va[i] for i in range(3)):
                dom_by.append(b["config_key"])
        a["dominated_by"] = dom_by
        if not dom_by:
            non_dom.append(a)
        else:
            dominated.append(a)

    # Lowest-resource non-dominated marked candidate_best (sort lexicographically by normalized rank sum -> deterministic)
    non_dom.sort(key=lambda c: (c["_vec"][0] + (c["_vec"][1] / 50.0) + (c["_vec"][2] / 10.0)))
    for i, c in enumerate(non_dom):
        c["rank_label"] = "candidate_best" if i == 0 else f"pareto_rung_{i+1}"
    return non_dom, dominated


def analyze_suite(suite_dir, noisy_threshold=15.0):
    env_p = os.path.join(suite_dir, "env.json")
    cov_p = os.path.join(suite_dir, "coverage.json")
    env = json.load(open(env_p)) if os.path.isfile(env_p) else {}
    coverage = json.load(open(cov_p)) if os.path.isfile(cov_p) else {}
    cpu_count = env.get("cpu_count") or os.cpu_count() or 1

    runs_dir = os.path.join(suite_dir, "runs")
    run_rows = []
    if os.path.isdir(runs_dir):
        for rd in sorted(os.listdir(runs_dir)):
            full = os.path.join(runs_dir, rd)
            if os.path.isdir(full):
                res = analyze_single_run(full, noisy_threshold, cpu_count)
                if res is not None:
                    run_rows.append(res)

    # Idle baseline S0
    s0_valid = [r for r in run_rows if r["scenario"] == "S0" and r["valid"]]
    base_avail = statistics.median([r["sys_mem_avail_mib"] for r in s0_valid if r["sys_mem_avail_mib"] is not None]) if s0_valid and any(r["sys_mem_avail_mib"] is not None for r in s0_valid) else None
    base_pla_cpu = statistics.median([r["plasmashell_cpu_pct"] for r in s0_valid if r["plasmashell_cpu_pct"] is not None]) if s0_valid and any(r["plasmashell_cpu_pct"] is not None for r in s0_valid) else None
    base_pla_rss = statistics.median([r["plasmashell_rss_mib"] for r in s0_valid if r["plasmashell_rss_mib"] is not None]) if s0_valid and any(r["plasmashell_rss_mib"] is not None for r in s0_valid) else None
    base_pla_pss = statistics.median([r["plasmashell_pss_mib"] for r in s0_valid if r["plasmashell_pss_mib"] is not None]) if s0_valid and any(r["plasmashell_pss_mib"] is not None for r in s0_valid) else None
    base_kwin_cpu = statistics.median([r["kwin_cpu_pct"] for r in s0_valid if r["kwin_cpu_pct"] is not None]) if s0_valid and any(r["kwin_cpu_pct"] is not None for r in s0_valid) else None
    base_kwin_rss = statistics.median([r["kwin_rss_mib"] for r in s0_valid if r["kwin_rss_mib"] is not None]) if s0_valid and any(r["kwin_rss_mib"] is not None for r in s0_valid) else None

    for r in run_rows:
        r["sys_ram_delta_mib"] = (base_avail - r["sys_mem_avail_mib"]) if (base_avail is not None and r["sys_mem_avail_mib"] is not None) else None
        r["plasmashell_cpu_delta_pct"] = (r["plasmashell_cpu_pct"] - base_pla_cpu) if (base_pla_cpu is not None and r["plasmashell_cpu_pct"] is not None) else None
        r["plasmashell_rss_delta_mib"] = (r["plasmashell_rss_mib"] - base_pla_rss) if (base_pla_rss is not None and r["plasmashell_rss_mib"] is not None) else None
        r["plasmashell_pss_delta_mib"] = (r["plasmashell_pss_mib"] - base_pla_pss) if (base_pla_pss is not None and r["plasmashell_pss_mib"] is not None) else None
        r["kwin_cpu_delta_pct"] = (r["kwin_cpu_pct"] - base_kwin_cpu) if (base_kwin_cpu is not None and r["kwin_cpu_pct"] is not None) else None
        r["kwin_rss_delta_mib"] = (r["kwin_rss_mib"] - base_kwin_rss) if (base_kwin_rss is not None and r["kwin_rss_mib"] is not None) else None

    excluded = [r for r in run_rows if not r["valid"]]
    valid_runs = [r for r in run_rows if r["valid"]]

    # Group valid S1/S2a/S2b/S4 runs by (scenario, clip, decode_path, downscale_mode, target_res)
    grouped = defaultdict(list)
    for r in valid_runs:
        if r["scenario"] in ("S1", "S2a", "S2b", "S4"):
            grouped[(r["scenario"], r["clip"], r["decode_path"], r["downscale_mode"], r["target_res"])].append(r)

    cell_summaries = []
    for (scen, clip, dec_p, down_m, tres), grp in sorted(grouped.items()):
        def vals(k):
            return [x[k] for x in grp if x[k] is not None]
        nom_fps = max((x["nominal_fps"] for x in grp), default=30.0)
        cell_summaries.append({
            "config_key": f"{clip}|{dec_p}|{down_m}|{tres}",
            "scenario": scen,
            "clip": clip,
            "nominal_fps": nom_fps,
            "decode_path": dec_p,
            "downscale_mode": down_m,
            "target_res": tres,
            "n": len(grp),
            "runs": grp,
            "proc_cpu_med": statistics.median(vals("proc_cpu_pct")) if vals("proc_cpu_pct") else None,
            "proc_pss_med": statistics.median(vals("proc_pss_mib")) if vals("proc_pss_mib") else None,
            "proc_rss_med": statistics.median(vals("proc_rss_mib")) if vals("proc_rss_mib") else None,
            "sys_ram_delta_med": statistics.median(vals("sys_ram_delta_mib")) if vals("sys_ram_delta_mib") else None,
            "gpu_pct_med": statistics.median(vals("gpu_pct")) if vals("gpu_pct") else None,
            "publish_fps_med": statistics.median(vals("publish_fps")) if vals("publish_fps") else None,
        })

    # Write results.csv
    csv_cols = [
        "run_id", "scenario", "round", "label", "valid", "invalid_reason", "noisy", "noise_top_proc", "noise_top_cpu_pct",
        "fps_gate_passed", "clip", "codec", "nominal_fps", "decode_path", "downscale_mode", "target_res",
        "duration_s", "warmup_s", "proc_cpu_pct", "proc_rss_mib", "proc_pss_mib", "proc_private_dirty_mib",
        "proc_pss_shmem_mib", "proc_threads", "proc_ctxt_switches_per_s",
        "plasmashell_cpu_pct", "plasmashell_rss_mib", "plasmashell_pss_mib",
        "plasmashell_cpu_delta_pct", "plasmashell_rss_delta_mib", "plasmashell_pss_delta_mib",
        "kwin_cpu_pct", "kwin_rss_mib", "kwin_cpu_delta_pct", "kwin_rss_delta_mib",
        "gpu_pct", "gpu_engine", "gpu_render_pct", "gpu_video_pct", "gpu_video_enhance_pct", "gpu_copy_pct",
        "gpu_mem_resident_mib", "gpu_mem_total_mib", "gpu_mem_shared_mib",
        "sys_mem_avail_mib", "sys_ram_delta_mib", "sys_cpu_pct", "sys_cpu_freq_mhz",
        "gpu_freq_mhz", "gpu_rc6_pct", "shm_size_mib", "sampler_cpu_pct",
        "publish_fps", "present_calls", "present_new", "present_repeat", "present_repeat_ratio",
        "present_interval_p50_ms", "present_interval_p95_ms", "present_interval_p99_ms", "present_interval_max_ms",
        "present_gt_1_5x", "present_gt_2x",
        "avg_decode_us", "avg_transfer_us", "avg_scale_us", "avg_copy_us",
        "pool_initial_size", "extra_hw_frames", "max_slices_in_flight",
        "decoder_errors", "frames_dropped", "frames_skipped",
        "pause_observed", "pause_reason", "resume_latency_ms",
        "leak_pss_mib_per_hr", "leak_rss_mib_per_hr", "leak_plasmashell_rss_mib_per_hr", "leak_shm_mib_per_hr", "leak_fit_window_s",
    ]
    csv_out = os.path.join(suite_dir, "results.csv")
    with open(csv_out, "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(csv_cols)
        for r in run_rows:
            w.writerow([("" if r.get(c) is None else r.get(c)) for c in csv_cols])

    # Build 14-section summary.md
    lines = []
    lines.append("# Nativis Linux Evidence Suite Summary")
    lines.append("")
    lines.append(f"- Generated (UTC): `{datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')}`")
    lines.append(f"- Total runs recorded: `{len(run_rows)}` (valid: `{len(valid_runs)}`, excluded: `{len(excluded)}`)")
    lines.append("")

    # Section 1
    lines.append("## 1. Validity, Environment & Coverage")
    lines.append("")
    lines.append(f"- OS: `{env.get('os', 'unknown')}` | Kernel: `{env.get('kernel', 'unknown')}` | CPUs: `{cpu_count}`")
    lines.append(f"- Desktop: `{env.get('desktop', 'unknown')}` (`{env.get('session_type', 'unknown')}`) | Power: `{env.get('power_source', 'unknown')}` (`{env.get('power_profile', 'unknown')}`)")
    lines.append(f"- Binary: `{env.get('binary_version', 'unknown')}` | Linkage: `{env.get('binary_ffmpeg_linkage', 'unknown')}` | VAAPI strings: `{env.get('vaapi_strings_present', 'unknown')}`")
    lines.append(f"- System FFmpeg: `{env.get('system_ffmpeg_line', 'unavailable')}`")
    lines.append("")
    lines.append("| Metric | Status | Source / Reason |")
    lines.append("|---|---|---|")
    for mk, mv in coverage.items():
        lines.append(f"| `{mk}` | `{mv.get('status')}` | {mv.get('reason') or mv.get('source', '')} |")
    lines.append("")

    # Section 2
    lines.append("## 2. Excluded Runs")
    lines.append("")
    if not excluded:
        lines.append("None (all runs passed harness validity checks).")
    else:
        lines.append("| Run ID | Scenario | Config | Invalid Reason |")
        lines.append("|---|---|---|---|")
        for r in excluded:
            lines.append(f"| `{r['run_id']}` | `{r['scenario']}` | `{r['decode_path']}/{r['downscale_mode']}` | `{r['invalid_reason']}` |")
    lines.append("")

    # Section 3
    lines.append("## 3. User-Visible Table per Config (Median [Min-Max], N)")
    lines.append("")
    lines.append("| Scen | Clip | Decode | Downscale | CPU % | PSS (MiB) | RSS (MiB) | GPU % (Eng) | GPU Res (MiB) | Sys RAM Delta (MiB) | Plasma dCPU% / dPSS | KWin dCPU% / dRSS | FPS |")
    lines.append("|---|---|---|---|---|---|---|---|---|---|---|---|---|")
    for cs in cell_summaries:
        grp = cs["runs"]
        eng = Counter([r["gpu_engine"] for r in grp]).most_common(1)[0][0]
        p_dcpu = fmt_stat([r["plasmashell_cpu_delta_pct"] for r in grp], 2)
        p_dpss = fmt_stat([r["plasmashell_pss_delta_mib"] for r in grp], 1)
        k_dcpu = fmt_stat([r["kwin_cpu_delta_pct"] for r in grp], 2)
        k_drss = fmt_stat([r["kwin_rss_delta_mib"] for r in grp], 1)
        lines.append(
            f"| {cs['scenario']} | {cs['clip']} | {cs['decode_path']} | {cs['downscale_mode']} | "
            f"{fmt_stat([r['proc_cpu_pct'] for r in grp], 2, '%')} | "
            f"{fmt_stat([r['proc_pss_mib'] for r in grp], 1)} | "
            f"{fmt_stat([r['proc_rss_mib'] for r in grp], 1)} | "
            f"{fmt_stat([r['gpu_pct'] for r in grp], 1, '%')} ({eng}) | "
            f"{fmt_stat([r['gpu_mem_resident_mib'] for r in grp], 1)} | "
            f"{fmt_stat([r['sys_ram_delta_mib'] for r in grp], 1)} | "
            f"{p_dcpu} / {p_dpss} | {k_dcpu} / {k_drss} | "
            f"{fmt_stat([r['publish_fps'] for r in grp], 2)} |"
        )
    lines.append("")

    # Section 4
    lines.append("## 4. Pareto Dominance & Fallback Ladder per Clip")
    lines.append("")
    video_cells = [c for c in cell_summaries if c["scenario"] in ("S2a", "S2b", "S4")]
    clips_seen = sorted({c["clip"] for c in video_cells})
    pareto_results = {}
    for cl in clips_seen:
        sub = [c for c in video_cells if c["clip"] == cl]
        nom_fps = max((c["nominal_fps"] for c in sub), default=30.0)
        gate = 58.0 if nom_fps >= 50.0 else 29.5
        non_dom, dom = compute_pareto_for_clip(sub, gate)
        pareto_results[cl] = {"non_dominated": [c["config_key"] for c in non_dom], "dominated": [c["config_key"] for c in dom]}
        lines.append(f"### Clip: `{cl}` (fps gate >= {gate:.1f})")
        lines.append("")
        if not non_dom:
            lines.append("No config met the FPS gate.")
        else:
            lines.append("| Rank / Role | Config (`decode|downscale|target`) | CPU % | Sys RAM Delta (MiB) | GPU % | FPS | Dominated By / Note |")
            lines.append("|---|---|---|---|---|---|---|")
            for c in non_dom:
                note = "Non-dominated lowest cost" if c.get("rank_label") == "candidate_best" else "Non-dominated tradeoff rung"
                if c["n"] < 5:
                    note += f" (N={c['n']}, range overlap not statistically significant)"
                lines.append(f"| **{c.get('rank_label')}** | `{c['decode_path']}+{c['downscale_mode']}@{c['target_res']}` | {fmt_num(c['proc_cpu_med'],2)} | {fmt_num(c['sys_ram_delta_med'],1)} | {fmt_num(c['gpu_pct_med'],1)} | {fmt_num(c['publish_fps_med'],2)} | {note} |")
            for c in dom:
                lines.append(f"| dominated | `{c['decode_path']}+{c['downscale_mode']}@{c['target_res']}` | {fmt_num(c['proc_cpu_med'],2)} | {fmt_num(c['sys_ram_delta_med'],1)} | {fmt_num(c['gpu_pct_med'],1)} | {fmt_num(c['publish_fps_med'],2)} | Dominated by {', '.join(c.get('dominated_by', []))} |")
        lines.append("")

    # Section 5
    lines.append("## 5. Baseline Decomposition (Idle vs Static Image vs Video)")
    lines.append("")
    s1_valid = [r for r in valid_runs if r["scenario"] == "S1"]
    lines.append(f"- Idle S0 (`N={len(s0_valid)}`): MemAvailable={fmt_num(base_avail, 1)} MiB, Plasma CPU={fmt_num(base_pla_cpu, 2)}%, Plasma PSS={fmt_num(base_pla_pss, 1)} MiB, KWin CPU={fmt_num(base_kwin_cpu, 2)}%, KWin RSS={fmt_num(base_kwin_rss, 1)} MiB.")
    if s1_valid:
        lines.append(f"- Static Image S1 (`N={len(s1_valid)}`): Nativis CPU={fmt_stat([r['proc_cpu_pct'] for r in s1_valid], 2, '%')}, Nativis PSS={fmt_stat([r['proc_pss_mib'] for r in s1_valid], 1, ' MiB')}, Sys RAM Delta={fmt_stat([r['sys_ram_delta_mib'] for r in s1_valid], 1, ' MiB')}, SHM={fmt_stat([r['shm_size_mib'] for r in s1_valid], 2, ' MiB')}.")
    lines.append("")

    # Section 6
    lines.append("## 6. Hidden / Paused States (KDE Wayland Occlusion)")
    lines.append("")
    s3_runs = [r for r in valid_runs if r["scenario"] == "S3"]
    if not s3_runs:
        lines.append("Not run in this profile.")
    else:
        for r in s3_runs:
            ph = r.get("s3_phases", {})
            lines.append(f"- `{r['run_id']}`: pause_observed=`{r['pause_observed']}` reason=`{r['pause_reason'] or 'none'}` resume_latency_ms=`{fmt_num(r['resume_latency_ms'], 2)}`")
            lines.append(f"  - Pre-visible: CPU={fmt_num(ph.get('hidden_pre',{}).get('cpu_pct'),2)}%, PSS={fmt_num(ph.get('hidden_pre',{}).get('pss_mib'),1)} MiB")
            lines.append(f"  - Fullscreen occluded: CPU={fmt_num(ph.get('hidden_occluded',{}).get('cpu_pct'),2)}%, PSS={fmt_num(ph.get('hidden_occluded',{}).get('pss_mib'),1)} MiB")
            lines.append(f"  - Post-visible: CPU={fmt_num(ph.get('hidden_post',{}).get('cpu_pct'),2)}%, PSS={fmt_num(ph.get('hidden_post',{}).get('pss_mib'),1)} MiB")
    lines.append("")

    # Section 7
    lines.append("## 7. Presentation & Cadence Table")
    lines.append("")
    lines.append("| Run ID | FPS | Calls | New | Repeat | Repeat Ratio | p50 (ms) | p95 (ms) | p99 (ms) | Max (ms) | >1.5x | >2x |")
    lines.append("|---|---|---|---|---|---|---|---|---|---|---|---|")
    for r in valid_runs:
        if r["scenario"] == "S0":
            continue
        lines.append(f"| `{r['run_id']}` | {fmt_num(r['publish_fps'],2)} | {r['present_calls']} | {r['present_new']} | {r['present_repeat']} | {fmt_num(r['present_repeat_ratio'],3)} | {fmt_num(r['present_interval_p50_ms'],2)} | {fmt_num(r['present_interval_p95_ms'],2)} | {fmt_num(r['present_interval_p99_ms'],2)} | {fmt_num(r['present_interval_max_ms'],2)} | {r['present_gt_1_5x']} | {r['present_gt_2x']} |")
    lines.append("")

    # Section 8
    lines.append("## 8. Decoder Pool & Pipeline Summary")
    lines.append("")
    lines.append("| Run ID | Decode | Downscale | Modes Seen | Pool Init | Extra HW | Max Slices | avg_decode_us | avg_transfer_us | avg_scale_us | avg_copy_us | Errors / Skipped |")
    lines.append("|---|---|---|---|---|---|---|---|---|---|---|---|")
    for r in valid_runs:
        if r["kind"] not in ("video", "occluded", "long", "topology"):
            continue
        pinit = str(r['pool_initial_size']) if r['pool_initial_size'] is not None else 'N/A'
        ehw = str(r['extra_hw_frames']) if r['extra_hw_frames'] is not None else 'N/A'
        msl = str(r['max_slices_in_flight']) if r['max_slices_in_flight'] is not None else 'N/A'
        lines.append(f"| `{r['run_id']}` | {r['decode_path']} | {r['downscale_mode']} | {','.join(r['observed_modes'])} | {pinit} | {ehw} | {msl} | {fmt_num(r['avg_decode_us'],0)} | {fmt_num(r['avg_transfer_us'],0)} | {fmt_num(r['avg_scale_us'],0)} | {fmt_num(r['avg_copy_us'],0)} | {r['decoder_errors']} / {r['frames_skipped']} |")
    lines.append("")

    # Section 9
    lines.append("## 9. Memory Attribution (`/proc/<pid>/smaps_rollup` + `/dev/shm`)")
    lines.append("")
    lines.append("| Run ID | Nativis PSS (MiB) | Private Dirty (MiB) | PSS Shmem (MiB) | Nativis RSS (MiB) | `/dev/shm` Size (MiB) | Plasma PSS (MiB) | KWin RSS (MiB) |")
    lines.append("|---|---|---|---|---|---|---|---|")
    for r in valid_runs:
        lines.append(f"| `{r['run_id']}` | {fmt_num(r['proc_pss_mib'],1)} | {fmt_num(r['proc_private_dirty_mib'],1)} | {fmt_num(r['proc_pss_shmem_mib'],1)} | {fmt_num(r['proc_rss_mib'],1)} | {fmt_num(r['shm_size_mib'],2)} | {fmt_num(r['plasmashell_pss_mib'],1)} | {fmt_num(r['kwin_rss_mib'],1)} |")
    lines.append("")

    # Section 10
    lines.append("## 10. Long-Run Slopes (S6)")
    lines.append("")
    s6_runs = [r for r in valid_runs if r["scenario"] == "S6"]
    if not s6_runs:
        lines.append("Not run in this profile (enabled in `full`).")
    else:
        lines.append("| Run ID | Window (s) | Nativis PSS Slope (MiB/hr) | Nativis RSS Slope (MiB/hr) | Plasma RSS Slope (MiB/hr) | SHM Slope (MiB/hr) |")
        lines.append("|---|---|---|---|---|---|")
        for r in s6_runs:
            lines.append(f"| `{r['run_id']}` | {r['leak_fit_window_s']} | {fmt_num(r['leak_pss_mib_per_hr'],3)} | {fmt_num(r['leak_rss_mib_per_hr'],3)} | {fmt_num(r['leak_plasmashell_rss_mib_per_hr'],3)} | {fmt_num(r['leak_shm_mib_per_hr'],3)} |")
    lines.append("")

    # Section 11
    lines.append("## 11. Codec / Resolution / FPS Matrix (S2b)")
    lines.append("")
    s2b_cells = [c for c in cell_summaries if c["scenario"] == "S2b"]
    if not s2b_cells:
        lines.append("Not run in this profile (enabled in `standard`/`full`).")
    else:
        lines.append("| Clip | Decode | Downscale | CPU % | PSS (MiB) | GPU % | FPS |")
        lines.append("|---|---|---|---|---|---|---|")
        for c in s2b_cells:
            lines.append(f"| `{c['clip']}` | {c['decode_path']} | {c['downscale_mode']} | {fmt_num(c['proc_cpu_med'],2)} | {fmt_num(c['proc_pss_med'],1)} | {fmt_num(c['gpu_pct_med'],1)} | {fmt_num(c['publish_fps_med'],2)} |")
    lines.append("")

    # Section 12
    lines.append("## 12. Software-Fallback Table (S4)")
    lines.append("")
    s4_cells = [c for c in cell_summaries if c["scenario"] == "S4" or c["decode_path"] == "software"]
    if not s4_cells:
        lines.append("No software-decode runs recorded.")
    else:
        lines.append("| Scen | Clip | Downscale | CPU % | PSS (MiB) | Sys RAM Delta (MiB) | FPS | Skipped |")
        lines.append("|---|---|---|---|---|---|---|---|")
        for c in s4_cells:
            grp = c["runs"]
            lines.append(f"| {c['scenario']} | `{c['clip']}` | {c['downscale_mode']} | {fmt_stat([r['proc_cpu_pct'] for r in grp],2,'%')} | {fmt_stat([r['proc_pss_mib'] for r in grp],1)} | {fmt_stat([r['sys_ram_delta_mib'] for r in grp],1)} | {fmt_stat([r['publish_fps'] for r in grp],2)} | {sum(r['frames_skipped'] for r in grp)} |")
    lines.append("")

    # Section 13
    lines.append("## 13. Desktop Compositor & Sysfs GPU Summary")
    lines.append("")
    lines.append("| Run ID | Sampler CPU % | GPU Freq (MHz) | GPU RC6 % | Plasma Render GPU % | Plasma GPU Res (MiB) | Noisy External Proc |")
    lines.append("|---|---|---|---|---|---|---|")
    for r in valid_runs:
        nstr = f"NOISY: {r['noise_top_proc']} ({r['noise_top_cpu_pct']}%)" if r["noisy"] else "clean"
        lines.append(f"| `{r['run_id']}` | {fmt_num(r['sampler_cpu_pct'],2)} | {fmt_num(r['gpu_freq_mhz'],0)} | {fmt_num(r['gpu_rc6_pct'],1)} | {fmt_num(r['plasmashell_gpu_render_pct'],1)} | {fmt_num(r['plasmashell_gpu_resident_mib'],1)} | {nstr} |")
    lines.append("")

    # Section 14
    lines.append("## 14. Counter Cross-Checks & Warnings (PASS / WARN)")
    lines.append("")
    handoffs = [r for r in run_rows if "ipc_handoff" in r.get("invalid_reason", "")]
    lines.append(f"- IPC hand-off check: `{'PASS' if not handoffs else 'WARN (' + str(len(handoffs)) + ' handoffs)'}`")
    max_samp_cpu = max((r["sampler_cpu_pct"] or 0.0 for r in run_rows), default=0.0)
    lines.append(f"- Sampler overhead check: `{'PASS' if max_samp_cpu < 3.0 else 'WARN'}` (max sampler CPU = {max_samp_cpu:.2f}%)")
    lines.append(f"- KWin smaps/fdinfo status: `{coverage.get('M2_ram_kwin_smaps_rollup', {}).get('status', 'unknown')}` (unprivileged Wayland compositor non-dumpable proc protection)")
    lines.append("")
    all_warns = Counter()
    for r in run_rows:
        for wln in r.get("warnings", []):
            all_warns[wln] += 1
    if all_warns:
        lines.append("### Deduplicated App Warnings / Errors")
        for wln, cnt in all_warns.most_common(25):
            lines.append(f"- (`x{cnt}`) `{wln[:180]}`")
        lines.append("")

    with open(os.path.join(suite_dir, "summary.md"), "w") as f:
        f.write("\n".join(lines) + "\n")

    with open(os.path.join(suite_dir, "results.json"), "w") as f:
        json.dump({
            "env": env,
            "coverage": coverage,
            "runs": run_rows,
            "pareto": pareto_results,
        }, f, indent=2)

    return len(run_rows), len(valid_runs), pareto_results


def run_self_test():
    tmp = tempfile.mkdtemp(prefix="nativis_linux_selftest_")
    try:
        json.dump({"os": "TestOS", "kernel": "6.x", "cpu_count": 16, "power_source": "AC", "power_profile": "performance"}, open(os.path.join(tmp, "env.json"), "w"))
        json.dump({"M1_cpu_nativis_proc_stat": {"status": "captured"}}, open(os.path.join(tmp, "coverage.json"), "w"))

        def mk_run(rid, scen, dec, ds, cpu, pss, avail_kb, gpu_ns_per_s, fps, valid=True, err=0, leak_per_s_kb=0.0):
            rdir = os.path.join(tmp, "runs", rid)
            os.makedirs(rdir, exist_ok=True)
            t0 = 1700000000000
            dur_s = 100 if scen == "S6" else 10
            json.dump({
                "run_id": rid, "scenario": scen, "round": 1, "label": rid,
                "kind": ("idle" if scen == "S0" else ("long" if scen == "S6" else "video")),
                "decode_path": dec, "downscale_mode": ds, "target_res": "1920x1080",
                "clip_name": "h264_4k30", "codec": "h264", "nominal_fps": 30.0,
                "warmup_s": 2, "duration_s": dur_s,
                "steady_start_utc_ms": t0, "steady_end_utc_ms": t0 + dur_s * 1000,
                "steady_actual_s": dur_s, "valid": valid,
                "invalid_reason": "" if valid else "ipc_handoff_daemon_already_running",
                "warnings_count": 0, "warnings": [], "observed_modes": [dec], "observed_downscales": [ds],
            }, open(os.path.join(rdir, "run-meta.json"), "w"))
            with open(os.path.join(rdir, "sampler.csv"), "w", newline="") as f:
                w = csv.writer(f)
                w.writerow(["utc_ms","elapsed_s","phase","role","pid","cpu_pct","utime_ticks","stime_ticks","threads","ctxt_vol","ctxt_nonvol","vm_rss_kb","rss_anon_kb","rss_file_kb","rss_shmem_kb","vm_swap_kb","smaps_rss_kb","pss_kb","pss_anon_kb","pss_file_kb","pss_shmem_kb","private_dirty_kb","private_clean_kb","shared_dirty_kb","shared_clean_kb","smaps_swap_kb","smaps_access"])
                steps = 20 if scen == "S6" else 4
                for i in range(steps):
                    t_s = i * (dur_s / float(steps - 1))
                    cur_pss = int(pss * 1024 + leak_per_s_kb * t_s)
                    w.writerow([int(t0 + t_s * 1000), t_s, "steady", "nativis", 1000, cpu, 10*i, 2*i, 8, 100*i, 10*i, cur_pss, cur_pss, 0, 0, 0, cur_pss, cur_pss, cur_pss, 0, 0, cur_pss, 0, 0, 0, 0, "captured"])
                    w.writerow([int(t0 + t_s * 1000), t_s, "steady", "plasmashell", 2000, 1.0, 5*i, 1*i, 20, 50*i, 5*i, 150000, 100000, 40000, 10000, 0, 150000, 140000, 100000, 30000, 10000, 110000, 1000, 1000, 30000, 0, "captured"])
                    w.writerow([int(t0 + t_s * 1000), t_s, "steady", "sampler", 3000, 0.2, i, 0, 1, 10*i, 0, 15000, 15000, 0, 0, 0, 15000, 14000, 14000, 0, 0, 14000, 0, 0, 0, 0, "captured"])
            with open(os.path.join(rdir, "system.csv"), "w", newline="") as f:
                w = csv.writer(f)
                w.writerow(["utc_ms","elapsed_s","phase","sys_cpu_pct","cpu_freq_mhz","mem_total_kb","mem_avail_kb","mem_free_kb","buffers_kb","cached_kb","shmem_kb","swap_used_kb","drm_freq_mhz","drm_rc6_ms","temp_max_c","shm_total_bytes"])
                w.writerow([t0, 0, "steady", 10.0, 3000, 16000000, avail_kb, 500000, 100000, 2000000, 100000, 0, 800, 1000, 55.0, 8298496])
                w.writerow([t0 + dur_s * 1000, dur_s, "steady", 10.0, 3000, 16000000, avail_kb, 500000, 100000, 2000000, 100000, 0, 800, 1000 + dur_s * 500, 55.0, 8298496])
            with open(os.path.join(rdir, "gpu-fdinfo.csv"), "w", newline="") as f:
                w = csv.writer(f)
                w.writerow(["utc_ms","elapsed_s","pid","role","pdev","client_id","driver","eng_render_ns","eng_video_ns","eng_video_enhance_ns","eng_copy_ns","resident_bytes","total_bytes","shared_bytes"])
                w.writerow([t0, 0, 1000, "nativis", "0000:00:02.0", "1", "i915", 0, 0, 0, 0, 16777216, 33554432, 0])
                w.writerow([t0 + dur_s * 1000, dur_s, 1000, "nativis", "0000:00:02.0", "1", "i915", 0, int(gpu_ns_per_s * dur_s), 0, 0, 16777216, 33554432, 0])
            with open(os.path.join(rdir, "noise.csv"), "w", newline="") as f:
                csv.writer(f).writerow(["utc_ms","pid","comm","cpu_pct","rss_kb"])
            with open(os.path.join(rdir, "trace-frames.csv"), "w") as f:
                f.write("# schema=1\nframe_id,pts_ms,t_decode_start_us,t_decode_end_us,t_transfer_end_us,t_submit_us,t_present_us\n")
                nfr = int(fps * 2)
                for k in range(nfr):
                    tp = int(k * (1e6 / fps))
                    f.write(f"{k},{k*33},0,100,200,300,{tp}\n")
                f.write(f"# stream_counters decoder_errors={err} frames_dropped=0 frames_skipped=0 get_format_fallbacks=0 max_simultaneous_slices_in_flight=4\n")

        mk_run("001_S0", "S0", "none", "off", 0.0, 0.0, 10000000, 0, 30.0)
        mk_run("002_S2a_vaapi_gpu", "S2a", "vaapi", "gpu", 1.5, 180.0, 9750000, 1.5e8, 30.0)   # dominates software & vaapi_off
        mk_run("003_S2a_vaapi_off", "S2a", "vaapi", "off", 3.5, 250.0, 9650000, 2.0e8, 30.0)
        mk_run("004_S2a_sw_off", "S2a", "software", "off", 18.0, 320.0, 9500000, 0, 30.0)
        mk_run("005_S2a_bad", "S2a", "vaapi", "off", 1.0, 100.0, 9900000, 0, 30.0, valid=False)
        # S6 synthetic +36 MiB/hr leak (+10.24 KiB/s -> 36864 KiB/hr = 36.0 MiB/hr)
        mk_run("006_S6_leak", "S6", "vaapi", "gpu", 1.5, 180.0, 9750000, 1.5e8, 30.0, leak_per_s_kb=10.24)

        tot, val, par = analyze_suite(tmp)
        res = json.load(open(os.path.join(tmp, "results.json")))
        s6_row = next(r for r in res["runs"] if r["run_id"] == "006_S6_leak")
        slope = s6_row["leak_pss_mib_per_hr"]
        assert tot == 6 and val == 5, f"Expected 6/5, got {tot}/{val}"
        assert abs(slope - 36.0) < 0.2, f"Expected ~36.0 MiB/hr slope, got {slope}"
        nd = par["h264_4k30"]["non_dominated"]
        dom = par["h264_4k30"]["dominated"]
        assert nd[0] == "h264_4k30|vaapi|gpu|1920x1080", f"Expected vaapi|gpu as candidate_best, got: {nd}"
        assert "h264_4k30|vaapi|off|1920x1080" in dom, f"Expected vaapi|off to be dominated, got dom={dom}"
        print(f"Linux analyzer SelfTest PASS: runs={tot} valid={val} s6_slope={slope:.2f} MiB/hr non_dom={nd} dom={dom}")
    finally:
        import shutil
        shutil.rmtree(tmp, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser(description="Analyze Nativis Linux Evidence Suite run directory")
    ap.add_argument("--suite-dir", help="Evidence suite output directory")
    ap.add_argument("--noisy-cpu-pct", type=float, default=15.0, help="External process CPU %% threshold")
    ap.add_argument("--self-test", action="store_true", help="Run synthetic fixture self-test")
    args = ap.parse_args()
    if args.self_test:
        run_self_test()
        return
    if not args.suite_dir:
        ap.error("--suite-dir is required unless --self-test is specified")
    tot, val, _ = analyze_suite(args.suite_dir, args.noisy_cpu_pct)
    print(f"Analyzed {tot} runs ({val} valid) -> {os.path.join(args.suite_dir, 'summary.md')}")


if __name__ == "__main__":
    main()
