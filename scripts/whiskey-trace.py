"""Read a local Nsight Graphics 2026.4 GPU Trace via its native stdio server.

Report action coverage. Gaps include uninstrumented work and must not be
interpreted as recoverable idle time. No game launch or cache access.
"""
import argparse
import bisect
import collections
import re
import contextlib
import json
from pathlib import Path
import subprocess
import sys


class Trace:
    def __init__(self, process):
        self.process = process
        self.request_id = 0
        self.rpc("server/discover")

    def rpc(self, method, **params):
        self.request_id += 1
        params["_meta"] = {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
            "io.modelcontextprotocol/clientInfo": {"name": "WhiskeyTrace", "version": "1"},
        }
        msg = dict(jsonrpc="2.0", id=self.request_id, method=method, params=params)
        self.process.stdin.write(json.dumps(msg).encode() + b"\n")
        self.process.stdin.flush()
        for line in self.process.stdout:
            reply = json.loads(line)
            if reply.get("id") != self.request_id:
                continue
            if "error" in reply:
                raise ValueError(reply["error"])
            return reply["result"]
        raise EOFError("Nsight server closed the connection")

    def call(self, method, **args):
        r = self.rpc("tools/call", name="gpu_trace." + method, arguments=args)
        value = r.get("structuredContent")
        if value is None:
            value = json.loads("".join(c["text"] for c in r["content"] if c["type"] == "text"))
        if r.get("isError") or value.get("error_code"):
            raise ValueError(value)
        return value

    def rows(self, method, **args):
        offset = 0
        while True:
            page = self.call(method, **args, offset=offset, limit=5000)
            rows = page["records"]
            if page["offset"] != offset or (not rows and page["total"] > offset):
                raise ValueError("Unexpected Nsight page")
            yield from rows
            offset += len(rows)
            if offset >= page["total"]:
                break


@contextlib.contextmanager
def server(exe):
    p = subprocess.Popen(
        [exe, "--transport", "stdio", "--profile", "native", "--tool-discovery", "flat-compact"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
    try:
        yield Trace(p)
    finally:
        p.stdin.close()
        try:
            p.wait(timeout=5)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()
        p.stdout.close()


def bounds(record):
    t = record["time_range"]
    return t["start_ns"], t["end_ns"]


def coverage(intervals):
    """Union length in ns. Ignore empty and backwards intervals."""
    stop = None
    total = 0
    for start, end in sorted(intervals):
        if end <= start:
            continue
        if stop is None or start >= stop:
            total += end - start
        elif end > stop:
            total += end - stop
        stop = max(end, stop) if stop is not None else end
    return total


def analyze_frame(frame, actions):
    lo, hi = bounds(frame)
    if hi <= lo:
        raise ValueError("Empty frame")
    by_queue = collections.defaultdict(list)
    activity = collections.defaultdict(list)
    types = collections.Counter()
    for family, index, action in actions:
        start, end = bounds(action)
        if lo <= start < hi:
            types[action["type"]] += 1
        span = max(lo, start), min(hi, end)
        if span[0] < span[1]:
            by_queue[f"{index}-{family}"].append(span)
            activity[family].append(span)
    gfx, compute = activity["graphics"], activity["compute"]
    together = coverage(gfx) + coverage(compute) - coverage(gfx + compute)
    covered = coverage(span for group in by_queue.values() for span in group)
    return {
        "frame": frame["frame_index"],
        "duration_ns": hi - lo,
        "action_starts": types,
        "queue_action_ns": {k: coverage(v) for k, v in by_queue.items()},
        "graphics_compute_overlap_ns": together,
        "any_action_ns": covered,
        "unattributed_ns": hi - lo - covered,
    }


def shader_samples(client, query, limit):
    """Use whole-trace samples even when instruction hotspots are unavailable.

    Nsight module hashes identify compiled DXIL, not guest shaders. Preserve
    the index and hash so callers can join against a verified pipeline map.
    """
    labels = {r["type_index"]: r["name"] for r in
              client.rows("get_shader_catalog", query="stall_reason_types", **query)}
    ranked = []
    for shader in client.rows("get_shader_catalog", query="shaders", **query):
        idx = shader["shader_index"]
        reply = client.call("get_shader_profile", query="performance", kind="shader",
                            shader_index=idx, **query)
        perf = reply.get("performance", {})
        if not reply.get("available") or not perf.get("sample_count"):
            continue
        reasons = [dict(r, name=labels.get(r["type_index"])) for r in perf.get("stall_reasons", [])]
        sass = perf.get("sass_counters", {})
        ranked.append(dict(shader_index=idx, stage=shader.get("type"),
                           module=shader.get("shader_module_hash"),
                           samples=perf["sample_count"], percent=perf.get("percent_of_total"),
                           stalls=reasons, sass=sass if sass.get("available") else None))
    ranked.sort(key=lambda entry: (-entry["samples"], entry["shader_index"]))
    return ranked[:limit]


def marker_bindings(markers, pipelines):
    """Associate only fully contained bindings in non-overlapping compute markers."""
    spans = []
    for marker in markers:
        match = re.fullmatch(r"compute ([0-9a-fA-F]{16})", marker["name"].split(" | ")[-1])
        start, end = bounds(marker)
        if match and start < end:
            spans.append((start, end, match[1].lower()))
    spans.sort()
    if any(a[1] > b[0] for a, b in zip(spans, spans[1:])):
        return
    starts = [span[0] for span in spans]
    for pipeline in pipelines:
        start, end = bounds(pipeline)
        index = bisect.bisect_right(starts, start) - 1
        if index >= 0 and start < end <= spans[index][1]:
            yield pipeline["pipeline_index"], spans[index][2]


def compute_labels(client, query, queues, ranked):
    """Report PIX correlations separately from module identity and sample totals."""
    shaders = {r["shader_index"]: r for r in ranked if r["stage"] == "compute"}
    if not shaders:
        return
    modules = {}
    for pipeline in client.rows("get_shader_catalog", query="pipelines", **query):
        indices = pipeline["shader_indices"]
        if len(indices) == 1 and indices[0] in shaders:
            modules[pipeline["pipeline_index"]] = indices[0]
    counts = collections.defaultdict(collections.Counter)
    for queue in queues:
        if queue["type"] not in ("graphics", "compute"):
            continue
        args = dict(query, queue_index=queue["queue_index"])
        markers = client.rows("get_timeline_events", query="markers", **args)
        bindings = client.rows("get_timeline_events", query="queue_ranges", kind="pipelines", **args)
        for idx, guest in marker_bindings(markers, bindings):
            if idx in modules:
                counts[modules[idx]][guest] += 1
    for idx, hits in counts.items():
        shaders[idx]["compute_marker_bindings"] = dict(hits)


def report(client, path, top=0):
    opened = client.call("open_trace", path=str(path.resolve(strict=True)))
    trace = opened["trace_id"]
    query = dict(trace_id=trace, device_index=opened["trace_info"]["main_device_index"])
    frames = list(client.rows("get_timeline_structure", query="frames", trace_id=trace))
    queues = list(client.rows("get_timeline_structure", query="queues", **query))
    actions = []
    for q in queues:
        idx = q["queue_index"]
        rows = client.rows("get_timeline_events", query="queue_ranges",
                           kind="actions", queue_index=idx, **query)
        actions.extend((q["type"], idx, a) for a in rows)
    summary = client.call("get_shader_catalog", query="summary", **query)
    samples = summary.get("sample_summary", {}).get("total_sample_count", 0)
    result = {
        "frames": [analyze_frame(frame, actions) for frame in frames],
        "queues": queues,
        "shader_samples": samples,
        "warnings": [],
    }
    if not frames or not any(q["type"] == "graphics" and q["action_count"] >= 1000 * len(frames)
                             for q in queues):
        result["warnings"].append("Low graphics action count. Verify world entry before analysis.")
    if samples:
        profile = client.call("get_shader_profile", query="hotspots_global", **query)
        result["hotspots"] = profile.get("records", [])
        if top:
            result["top_shaders"] = shader_samples(client, query, top)
            compute_labels(client, query, queues, result["top_shaders"])
            if not result["top_shaders"]:
                result["warnings"].append("No samples attributed to individual shaders.")
    else:
        result["warnings"].append("No shader samples. Do not infer compiler feedback from this trace.")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path)
    parser.add_argument("--mcp", default="ngfx-mcp.exe", help="Path to NVIDIA's ngfx-mcp.exe")
    parser.add_argument("--top", type=int, default=0, help="Rank sampled modules by whole-trace samples")
    args = parser.parse_args()
    if args.top < 0:
        parser.error("--top must be non-negative")
    with server(args.mcp) as client:
        audit = report(client, args.trace, args.top)
    json.dump(audit, sys.stdout, indent=2)
    print()


if __name__ == "__main__":
    main()
