"""Trace changes in unpacked diagnostic PRB1 texture snapshots (Python 3).

Run with a record-<frame>-<n> directory. No GPU or third-party dependencies.
A change on input means the write occurred between observations. A change
on output with a matching input identifies a writer, not a rendering fault.
Unknown formats and missing files are gaps, never evidence of equality.
"""
import argparse
import hashlib
from pathlib import Path
import re
import struct

# Bytes per pixel of supported uncompressed DXGI footprint formats.
BPP = {
    2: 16, 10: 8, 11: 8, 16: 8, 24: 4, 26: 4, 27: 4, 28: 4,
    29: 4, 34: 4, 39: 4, 41: 4, 42: 4, 49: 2, 54: 2,
    61: 1, 62: 1, 87: 4,
}
COPY = re.compile(
    r"  copy file ([^/\\ ]+) role (in|out) place (.+?) resource (\w+) host (\w+)"
    r" format (\d+) footprint (\d+) size (\d+x\d+x\d+) box ([\d,]+)"
)


def fingerprint(path, box, footprint):
    with path.open("rb") as data:
        magic, width, height, fmt, pitch, rows = struct.unpack("<4s5I", data.read(24))
        if magic != b"PRB1" or fmt != footprint or rows != height:
            raise ValueError("incompatible header")
        if (width, height) != box[2:] or fmt not in BPP:
            raise ValueError("unsupported layout")
        size = width * BPP[fmt]
        if not 0 < size <= pitch or not rows or 24 + rows * pitch != path.stat().st_size:
            raise ValueError("unexpected byte count")
        digest = hashlib.blake2b(digest_size=32)
        for _ in range(rows):
            row = data.read(pitch)
            if len(row) != pitch:
                raise ValueError("short row")
            digest.update(row[:size])
        return digest.digest()


def trace(folder, minimum):
    last = {}
    gaps = 0
    with (folder / "index.txt").open(encoding="utf-8") as index:
        for line in index:
            if line.startswith("exec "):
                job = line.split()[1]
                program = line.split(" program ")[1].split(" what ")[0]
                continue
            if not line.startswith("  copy "):
                continue
            match = COPY.match(line)
            if not match:
                gaps += 1
                continue
            name, role, place, title, host, fmt, footprint, size, coords = match.groups()
            if int(size.split("x")[0]) < minimum:
                continue
            key = title, host, fmt, footprint, size, coords
            try:
                digest = fingerprint(folder / name, tuple(map(int, coords.split(","))), int(footprint))
            except (ValueError, OSError, struct.error) as exc:
                print("gap", name, exc)
                gaps += 1
                last.pop(key, None)
                continue
            state = "first"
            if key in last:
                old_job, old_role, old_digest = last[key]
                if digest == old_digest:
                    state = "same"
                elif job == old_job and old_role == "in" and role == "out":
                    state = "written"
                else:
                    state = "changed"
            last[key] = job, role, digest
            print(job, program, role, title, host, size, state, digest.hex()[:16], name, place)
    print("unresolved copies", gaps)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--min-width", type=int, default=0)
    args = parser.parse_args()
    trace(args.directory, args.min_width)
