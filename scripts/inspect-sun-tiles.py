"""Measure 16x16 shadow holes against their classification flags in PRB1 captures.

Use a diagnostics build with LARP_RECORD=922e1d0e and LARP_RECORD_SHOT,
then pass one or more capture roots or record directories. Requires NumPy.
No gameplay inputs are replayed. A black tile with three bright neighbours
is a diagnostic candidate, not proof that a particular shadow is invalid.
"""
import argparse
from collections import Counter
import json
from pathlib import Path
import re
import struct

import numpy as np


def plane(root, lines, suffix, expected_format, expected_size):
    matches = [line.split() for line in lines if f"-{suffix}.prb " in line]
    if len(matches) != 1:
        raise ValueError(f"expected one {suffix} plane")
    meta = matches[0]

    def field(name):
        return meta[meta.index(name) + 1]

    x, y, w, h = map(int, field("box").split(","))
    name = field("file")
    if Path(name).name != name or field("size") != expected_size:
        raise ValueError(f"unexpected resource {name}")
    b = (root / name).read_bytes()
    magic, width, height, fmt, pitch, rows = struct.unpack_from("<4s5I", b)
    if (magic, width, height, fmt, rows) != (b"PRB1", w, h, expected_format, h):
        raise ValueError(f"unexpected header {name}")
    if pitch < w or len(b) < 24 + pitch * (h - 1) + w:
        raise ValueError(f"incomplete plane {name}")
    return x, y, np.ndarray((h, w), np.uint8, b, 24, (pitch, 1))


def measure(root, lines, event):
    fx, fy, flags = plane(root, lines, f"e{event}-in-compute-t1-5-srv", 62, "240x135x1")
    x, y, mask = plane(root, lines, f"e{event}-out-compute-t0-63-uav", 61, "3840x2160x1")
    # The two boxes are rounded independently. Use only whole physical tiles.
    x0, y0 = max(fx, (x + 15) // 16), max(fy, (y + 15) // 16)
    x1 = min(fx + flags.shape[1], (x + mask.shape[1]) // 16)
    y1 = min(fy + flags.shape[0], (y + mask.shape[0]) // 16)
    if x1 - x0 < 3 or y1 - y0 < 3:
        raise ValueError("no complete interior tile")
    grid = mask[16*y0-y:16*y1-y, 16*x0-x:16*x1-x]
    m = grid.reshape(y1 - y0, 16, x1 - x0, 16).mean((1, 3))
    f = flags[y0-fy+1:y1-fy-1, x0-fx+1:x1-fx-1]
    sides = np.stack([m[1:-1, :-2], m[1:-1, 2:], m[:-2, 1:-1], m[2:, 1:-1]])
    holes = (m[1:-1, 1:-1] == 0) & ((sides > 180).sum(0) >= 3)
    return dict(record=root.name, event=int(event), tiles=f.size,
                saturated=int((f == 255).sum()), isolated=int(holes.sum()),
                isolated_flags=dict(Counter(f[holes].tolist())))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("captures", nargs="+", type=Path)
    args = parser.parse_args()
    incomplete = False
    for path in args.captures:
        records = [path] if (path / "index.txt").exists() else sorted(path.glob("record-*-*"))
        if not records:
            parser.error(f"no records in {path}")
        for record in records:
            index = (record / "index.txt").read_text(encoding="utf8")
            events = re.findall(r"^exec (\d+) .* program compute:922e1d0ee1e19a85 ", index, re.M)
            if not events:
                incomplete = True
                print(json.dumps(dict(record=record.name, missing="shadow dispatch")))
            for event in events:
                print(json.dumps(measure(record, index.splitlines(), event)))
    raise SystemExit(1 if incomplete else 0)
