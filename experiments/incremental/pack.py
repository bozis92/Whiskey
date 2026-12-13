"""Pack an exported SRV range and optional count-buffer word without touching a live device."""
import argparse
import pathlib
import struct


def read_range(path, offset, size):
    if offset < 0 or offset % 4:
        raise ValueError("offset must be a nonnegative byte multiple of four")
    with path.open("rb") as f:
        f.seek(offset)
        data = f.read(size)
    if len(data) != size:
        raise ValueError(f"short input range in {path}")
    return data


def main():
    p = argparse.ArgumentParser()
    p.add_argument("arguments", type=pathlib.Path)
    p.add_argument("output", type=pathlib.Path)
    p.add_argument("--indexed", action="store_true")
    p.add_argument("--offset", type=int, default=0)
    p.add_argument("--stride", type=int, required=True)
    p.add_argument("--capacity", type=int, required=True)
    p.add_argument("--count-buffer", type=pathlib.Path)
    p.add_argument("--count-offset", type=int, default=0)
    a = p.parse_args()
    if not (20 if a.indexed else 16) <= a.stride <= 256 or a.stride % 4:
        p.error("invalid stride")
    if not 1 <= a.capacity <= 65535 * 64 or a.stride * a.capacity + 16 > 256 << 20:
        p.error("invalid capacity")
    count = a.capacity
    if a.count_buffer is not None:
        count, = struct.unpack("<I", read_range(a.count_buffer, a.count_offset, 4))
    elif a.count_offset:
        p.error("count offset requires a count buffer")
    raw = read_range(a.arguments, a.offset, a.stride * a.capacity)
    with a.output.open("xb") as out:
        out.write(struct.pack("<4I", int(a.indexed), a.stride, a.capacity, count))
        out.write(raw)


if __name__ == "__main__":
    main()
