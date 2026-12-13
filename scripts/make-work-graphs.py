"""Build optional paired compute/node programs outside the normal shader cache."""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
DEFAULT = ["34fb51b8a0312e82", "940c2635dc1312f4", "191ecaed66eea3b1"]


def compile_shader(dxc, source, output, library=False, *defines):
    # Keep the companion CS byte-for-byte in sync with apps/larp/build.rs.
    target = ["lib_6_8"] if library else ["cs_6_6", "-E", "main"]
    subprocess.run([dxc, "-nologo", "-T", *target, "-HV", "2021", "-O3",
                    "-Qstrip_reflect", *defines, "-I", str(source.parent),
                    "-I", str(ROOT / "shaders/replace"), str(source), "-Fo", str(output)], check=True)


def broadcast(source):
    pattern = r"(?im)^([ \t]*(?:\[WaveSize\([^\n]+\)\]\s*)?\[numthreads\([^\n]+\)\]\s*)void\s+main\s*\("
    prefix = """struct WhiskeyGrid { uint3 dims : SV_DispatchGrid; };
[Shader("node")]
[NodeLaunch("broadcasting")]
[NodeIsProgramEntry]
[NodeMaxDispatchGrid(4096,4095,1)]
"""
    text, n = re.subn(pattern, lambda m: prefix + m[1] +
                      "void WhiskeyMain(DispatchNodeInputRecord<WhiskeyGrid> job, ", source)
    if n != 1:
        raise ValueError("expected one compute entry with explicit numthreads")
    entry = re.search(r"void WhiskeyMain\(([^)]*)\)\s*\{", text)
    group = re.search(r"uint3\s+(\w+)\s*:\s*SV_GroupID\b", entry[1]) if entry else None
    if not group or "SV_DispatchThreadID" in entry[1]:
        return b"WGD1", text
    # Replace only the group coordinate. Wave shape, lane, group index and
    # synchronization in the entire original body remain untouched.
    start = text.index(prefix)
    prelude = (ROOT / "experiments/incremental/grid.hlsl").read_text(encoding="utf-8")
    coord = group[1]
    text = (text[:start] + prelude + prefix[prefix.index('[Shader'):].replace(
        '[NodeIsProgramEntry]\n', '').replace("4096,4095,1", "65535,1,1") +
        text[start + len(prefix):entry.start()] +
        "void WhiskeyKernel(" + entry[1].replace("WhiskeyGrid", "WhiskeyWork").replace(
            group[0], "uint3 whiskeyRow : SV_GroupID") + ")\n{\n    uint3 " +
        coord + " = uint3(whiskeyRow.x, job.Get().yz);" + text[entry.end():])
    return b"WGI1", text


def build():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dxc", required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("shaders", nargs="*", default=DEFAULT)
    args = parser.parse_args()
    args.out.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(dir=args.out) as tmp:
        temp = Path(tmp)
        compile_shader(args.dxc, ROOT / "experiments/incremental/rect.hlsl",
                       temp / "rect.lib", True, "-DGRAPH=1")
        (temp / "rect.lib").replace(args.out / "rect.lib")
        for key in args.shaders:
            if not re.fullmatch("[0-9a-f]{16}", key):
                raise ValueError(key)
            source = ROOT / "shaders/replace" / (key + ".compute.hlsl")
            node = temp / source.name
            tag, body = broadcast(source.read_text(encoding="utf-8-sig"))
            node.write_text(body, encoding="utf-8")
            compile_shader(args.dxc, source, temp / "original")
            compile_shader(args.dxc, node, temp / "node", True)
            # Atomic pair. The runtime compares the full companion against the PSO.
            pair = temp / (key + ".pair")
            original = (temp / "original").read_bytes()
            pair.write_bytes(tag + len(original).to_bytes(4, "little") + original + (temp / "node").read_bytes())
            pair.replace(args.out / pair.name)
            print(key, "paired")


if __name__ == "__main__":
    build()
