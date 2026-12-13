"""Review complete private run logs. This does not validate image quality or measure FPS."""
import argparse
import json
from collections import Counter
from pathlib import Path
import re


def audit(lines):
    defects = Counter()
    first = {}
    samples = Counter()
    graphs = set()
    stalls = {}
    hitches = []
    margins = []
    peaks = {}
    observed = generated = 0
    focus = Counter()

    def issue(reason, line):
        defects[reason] += 1
        first.setdefault(reason, line.strip()[:480])

    for line in lines:
        if " ERROR " in line or "device removed" in line.lower():
            issue("error", line)
        if "pipeline" in line and (re.search(r"\brefused\b(?!=0\b)", line) or "signature link failed" in line):
            issue("pipeline refusal", line)
        if "indirect execution: dropped" in line:
            issue("indirect drop warning", line)
        if "graph unavailable" in line or "work graph too large" in line:
            issue("graph fallback", line)
        if "hitch: frame interval exceeded threshold" in line:
            # These timings may overlap. Do not add them together or infer
            # a GPU bottleneck from the time left over.
            fields = {k: float(v) for k, v in re.findall(r"\b(\w+_ms|draws|making)=(\d+(?:\.\d+)?)\b", line)}
            if "dt_ms" in fields:
                hitches.append(dict(at=line.split()[0], **fields))
        if "stall on draw/dispatch" in line:
            # Several recording threads can wait on one creation.
            m = re.search(r"ms=(\d+).*?frame=(\d+).*?shaders=\[([^\]]+)\]", line)
            if m:
                key = (m[2], m[3])
                stalls[key] = max(stalls.get(key, 0), int(m[1]))
        if "recorded DispatchGraph" in line:
            shader = re.search(r'shader="?([a-zA-Z0-9_-]+)', line)
            if shader:
                graphs.add(shader[1])
        if "shader replacements: folder read" in line:
            m = re.search(r"usable=(\d+).*refused=(\d+)", line)
            if m:
                samples["usable replacements"] = int(m[1])
                if int(m[2]):
                    issue("replacement refusal", line)
        if "dropped per frame:" in line:
            m = re.search(r"dropped per frame: ([\d.]+) without a host pipeline .*? ([\d.]+) indirect executions", line)
            if m:
                samples["draw reports"] += 1
                if float(m[1]) > 0:
                    issue("missing PSO", line)
                if float(m[2]) > 0:
                    issue("indirect drops", line)
            else:
                issue("unknown report format", line)
        if "uav_null=" in line:
            samples["binding reports"] += 1
            required = ("uav_null", "live_mismatch", "srv_live_mismatch")
            for key in (*required, "null_slot", "uav_no_root", "uav_outside_table", "uav_no_record",
                        "uav_stage_failed", "uav_no_view", "srv_typed_raw"):
                m = re.search(rf"\b{key}=([\d.]+)", line)
                if m:
                    value = float(m[1])
                    peaks[key] = max(peaks.get(key, 0.0), value)
                    if key in required and value > 0:
                        issue(key, line)
                elif key in required:
                    issue("missing binding field " + key, line)
        if "card memory summary" in line:
            m = re.search(r"\bcard_mb=(\d+) budget_mb=(\d+)", line)
            if m:
                margins.append(int(m[2]) - int(m[1]))
                if margins[-1] < 0:
                    issue("over budget", line)
        if "DLSS frame generation: running" in line:
            m = re.search(r"focused=(true|false) observed_presents=(\d+) observed_extra=(\d+)", line)
            if m:
                focus[m[1]] += int(m[2])
                observed += int(m[2])
                generated += int(m[3])
    slow = sorted(((ms, *key) for key, ms in stalls.items()), reverse=True)
    return dict(samples=dict(samples), peak_bindings_per_frame=peaks, flagged_lines=dict(defects), first=first,
                hitch_reports=len(hitches),
                longest_intervals=sorted(hitches, key=lambda h: -h["dt_ms"])[:10],
                pipeline_waits_ms_frame_stages=slow[:20], stalled_pairs_by_frame=len(slow),
                graph_shaders=sorted(graphs), min_logged_headroom_mib=min(margins, default=None),
                fg_observations=observed, fg_extra=generated, fg_focus=dict(focus))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument("--bindings", action="store_true")
    parser.add_argument("--graph", action="store_true")
    parser.add_argument("--fg2x", action="store_true")
    args = parser.parse_args()
    with args.log.open(encoding="utf-8", errors="replace") as stream:
        report = audit(stream)
    missing = []
    if not report["samples"].get("draw reports"):
        missing.append("draw reports")
    if not report["samples"].get("usable replacements"):
        missing.append("replacement loader")
    if args.bindings and not report["samples"].get("binding reports"):
        missing.append("binding reports")
    if args.graph and not report["graph_shaders"]:
        missing.append("DispatchGraph")
    if args.fg2x and (not report["fg_observations"] or report["fg_extra"] < report["fg_observations"]):
        missing.append("sustained observed 2x")
    print(json.dumps(dict(report, missing=missing), indent=2))
    return int(bool(missing or report["flagged_lines"]))


if __name__ == "__main__":
    raise SystemExit(main())
