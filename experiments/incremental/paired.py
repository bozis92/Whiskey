"""Summarize matched standalone kernel costs. Does not predict game FPS."""
import collections
import csv
import math
import statistics
import sys


def main():
    trials = collections.defaultdict(dict)
    with open(sys.argv[1], encoding="utf-8-sig", newline="") as source:
        for row in csv.DictReader(source):
            if row["class"] != "equivalent" or row["exact"] != "1":
                continue
            key = tuple(row[k].strip() for k in
                        ("capture_sha256", "device", "driver", "clock_mhz", "resolution", "rounds", "pair"))
            name = row["mode"].strip()
            cost = float(row["gpu_us"])
            if (not all(key) or not math.isfinite(cost) or cost <= 0 or name in trials[key]
                    or len(key[0]) != 64 or any(c not in "0123456789abcdefABCDEF" for c in key[0])):
                raise ValueError(f"invalid or duplicate trial {key} {name}")
            trials[key][name] = cost

    costs = collections.defaultdict(list)
    for key, modes in trials.items():
        for base, alt in (("original", "native"), ("original", "graph"), ("native", "spirv")):
            if base in modes and alt in modes:
                costs[key[:-1] + (base, alt)].append((modes[base], modes[alt]))
    if not costs:
        raise ValueError("no exact, equivalent pairs")
    writer = csv.writer(sys.stdout)
    writer.writerow(("capture_sha256", "device", "driver", "clock_mhz", "resolution", "rounds",
                     "base", "alternative", "pairs", "median_base_us", "median_alt_us",
                     "median_delta_us", "mad_delta_us", "positive_pairs"))
    median = statistics.median
    for key, pairs in sorted(costs.items()):
        deltas = [a - b for a, b in pairs]
        mid = median(deltas)
        writer.writerow((*key, len(pairs), median(a for a, _ in pairs), median(b for _, b in pairs),
                         mid, median(abs(d - mid) for d in deltas), sum(d > 0 for d in deltas)))


if __name__ == "__main__":
    main()
