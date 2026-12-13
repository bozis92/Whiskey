"""Find screen-aligned 16px dark squares in native 4K diagnostics captures.

Run with Python, Pillow and numpy. Arguments are the capture directory and
one or more frame numbers. Use LARP_CAPTURE_FULLRES=1. On a diagnostics
build, LARP_CAPTURE_UHD_TARGETS=1 also provides a smaller set of render
targets for on-demand captures. Correlation is a lead, never a proof of
ownership. Targets may be overwritten or aliased by the end of the frame.
"""
import argparse
import json
from pathlib import Path

import numpy as np
from PIL import Image


def luma(path):
    with Image.open(path) as image:
        return np.asarray(image.convert("L"), dtype=np.int16)


def tiles(img, size):
    rows, cols = (n // size for n in img.shape)
    a = img[:rows * size, :cols * size].reshape(rows, size, cols, size)
    a = a.transpose(0, 2, 1, 3)
    pad = max(1, size * 3 // 16)
    centre = a[:, :, pad:-pad, pad:-pad]
    avg = centre.mean((2, 3))
    spread = np.ptp(centre, axis=(2, 3))
    edges = np.stack([a[:, :, pad:-pad, 0], a[:, :, pad:-pad, -1],
                      a[:, :, 0, pad:-pad], a[:, :, -1, pad:-pad]], axis=2)
    return (spread < 50) & ((edges.mean(3) > avg[:, :, None] + 30).sum(2) >= 3), avg


def compare(capture, frame):
    stem = f"frame-{frame}"
    screen = luma(capture / (stem + ".png"))
    if screen.shape != (2160, 3840):
        raise ValueError("Expected a full-size native UHD frame")
    aligned, _ = tiles(screen, 16)
    offset, _ = tiles(screen[8:, 8:], 16)
    # Exclude outer edges so all four neighbours exist on every grid.
    aligned[[0, -1], :] = False
    aligned[:, [0, -1]] = False
    y, x = np.where(aligned)
    matches = []
    for path in sorted(capture.glob(stem + "-*-f*.png")) if len(y) else []:
        image = luma(path)
        height, width = image.shape
        if width not in (3840, 1920, 960) or height < width * 9 // 16:
            continue
        hit, avg = tiles(image[:width * 9 // 16], width // 240)
        centre = avg[y, x]
        neighbours = (avg[y-1, x] + avg[y+1, x] + avg[y, x-1] + avg[y, x+1]) / 4
        delta = neighbours - centre
        matches.append(dict(file=path.name, same_boxes=int(hit[aligned].sum()),
                            contrast=round(float(delta.mean()), 2),
                            dark=int((delta > 30).sum()), bright=int((delta < -30).sum())))
    return dict(frame=frame, aligned=int(aligned.sum()), offset8=int(offset[1:, 1:].sum()),
                xy=list(zip((x * 16).tolist(), (y * 16).tolist())),
                targets=sorted(matches, key=lambda m: -abs(m["contrast"])))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture", type=Path)
    parser.add_argument("frames", type=int, nargs="+")
    args = parser.parse_args()
    print(json.dumps([compare(args.capture, n) for n in args.frames], indent=2))
