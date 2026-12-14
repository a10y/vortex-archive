#!/usr/bin/env python3
"""Benchmark `var` against `tar` + gzip on one directory tree.

    bench/bench.py DATASET_DIR [--name NAME] [--runs N] [--select-runs N] [--json OUT]

Measures, for each tool:

* compression speed           create an archive of the tree
* full decompression speed    extract the whole archive into an empty directory
* selective decompression     extract one file, for a file at the start, middle and end
* file size                   bytes of the archive

Every timing is a fresh process, so it includes start-up and opening the archive. Wall time is
the median of the runs; CPU time (user + system, summed over threads) is reported next to it
because `var` compresses and decompresses on all cores while `tar` + gzip uses one.

The page cache is warm for every run: the tree is read once before timing starts, and the
archives are read back right after they are written.
"""

import argparse
import json
import os
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
VAR = REPO / "target" / "release" / "var"
# Keep bsdtar on macOS from adding AppleDouble files and xattrs that `var` does not store.
TAR_ENV = dict(os.environ, COPYFILE_DISABLE="1")


def run(cmd, cwd):
    """Run `cmd`, returning (wall seconds, cpu seconds)."""
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.perf_counter()
    subprocess.run(cmd, cwd=cwd, env=TAR_ENV, check=True, stdout=subprocess.DEVNULL)
    wall = time.perf_counter() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu = (after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime)
    return wall, cpu


def make_writable(path):
    for root, dirs, _ in os.walk(path):
        for d in dirs:
            p = os.path.join(root, d)
            if not os.path.islink(p):
                os.chmod(p, 0o755)


def clear(path):
    if path.exists():
        make_writable(path)
        shutil.rmtree(path)
    path.mkdir(parents=True)


def measure(cmd, cwd, runs, before_each=None):
    """Median wall and CPU seconds of `runs` runs, plus the fastest wall time."""
    walls, cpus = [], []
    for _ in range(runs):
        if before_each:
            before_each()
        wall, cpu = run(cmd, cwd)
        walls.append(wall)
        cpus.append(cpu)
    return {"wall": statistics.median(walls), "min": min(walls), "cpu": statistics.median(cpus)}


def tree_stats(root):
    files = size = 0
    for dirpath, _, filenames in os.walk(root):
        for name in filenames:
            path = os.path.join(dirpath, name)
            if os.path.isfile(path) and not os.path.islink(path):
                files += 1
                size += os.path.getsize(path)
                with open(path, "rb") as f:  # warm the page cache
                    while f.read(1 << 20):
                        pass
    return files, size


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("dataset", type=Path)
    parser.add_argument("--name")
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--select-runs", type=int, default=20)
    parser.add_argument("--json", type=Path)
    parser.add_argument("--var-args", default="", help="extra arguments for `var -c`")
    args = parser.parse_args()

    dataset = args.dataset.resolve()
    parent, base = dataset.parent, dataset.name
    name = args.name or base
    if not VAR.exists():
        sys.exit(f"{VAR} not found: run `cargo build --release` first")

    files, size = tree_stats(dataset)
    print(f"dataset {name}: {files} files, {size / 1e6:.1f} MB", file=sys.stderr)

    work = Path(tempfile.mkdtemp(prefix="var-bench-", dir=parent))
    try:
        tools = {
            "tar.gz": {
                "archive": work / "a.tar.gz",
                "create": ["tar", "-czf", str(work / "a.tar.gz"), base],
                "extract": ["tar", "-xzf", str(work / "a.tar.gz")],
            },
            "var": {
                "archive": work / "a.var",
                "create": [str(VAR), "-cf", str(work / "a.var"), *args.var_args.split(), base],
                "extract": [str(VAR), "-xf", str(work / "a.var")],
            },
        }

        results = {}
        for tool, spec in tools.items():
            print(f"  {tool}: create", file=sys.stderr)
            result = {"create": measure(spec["create"], parent, args.runs)}
            result["size"] = spec["archive"].stat().st_size
            spec["archive"].read_bytes()
            results[tool] = result

        # Members to pull out one at a time: regular files at the start, middle and end of the
        # archive, in the order `tar` stored them.
        listing = subprocess.run(
            ["tar", "-tzf", str(tools["tar.gz"]["archive"])],
            env=TAR_ENV, check=True, capture_output=True, text=True,
        ).stdout.splitlines()
        members = [m for m in listing if not m.endswith("/") and (parent / m).is_file()
                   and not (parent / m).is_symlink()]
        picks = {
            "first": members[0],
            "middle": members[len(members) // 2],
            "last": members[-1],
        }

        out = work / "out"
        for tool, spec in tools.items():
            print(f"  {tool}: extract", file=sys.stderr)
            results[tool]["extract"] = measure(
                spec["extract"], out, args.runs, before_each=lambda: clear(out))
            # Check the last full extraction against the source before trusting any number.
            diff = subprocess.run(["diff", "-r", "--no-dereference", str(dataset), str(out / base)],
                                  capture_output=True, text=True)
            if diff.returncode != 0:
                sys.exit(f"{tool}: extracted tree differs from source:\n{diff.stdout[:2000]}")

            results[tool]["select"] = {}
            for position, member in picks.items():
                print(f"  {tool}: select {position}", file=sys.stderr)
                results[tool]["select"][position] = measure(
                    spec["extract"] + [member], out, args.select_runs,
                    before_each=lambda: clear(out))
                got = (out / member).read_bytes()
                if got != (parent / member).read_bytes():
                    sys.exit(f"{tool}: selectively extracted {member} differs from source")
    finally:
        make_writable(work)
        shutil.rmtree(work)

    report = {"name": name, "files": files, "bytes": size, "runs": args.runs,
              "select_runs": args.select_runs, "picks": picks, "results": results}
    print(render(report), flush=True)
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(report, indent=2) + "\n")


def render(report):
    tar, var = report["results"]["tar.gz"], report["results"]["var"]
    mb = report["bytes"] / 1e6

    def speed(r):
        return f"{r['wall']:.2f} s ({mb / r['wall']:.0f} MB/s, {r['cpu']:.2f} s CPU)"

    def ms(r):
        return f"{r['wall'] * 1e3:.1f} ms"

    def ratio(a, b):
        return f"{a / b:.1f}x"

    rows = [
        ("Compression", speed(tar["create"]), speed(var["create"]),
         ratio(tar["create"]["wall"], var["create"]["wall"]) + " faster"),
        ("Full decompression", speed(tar["extract"]), speed(var["extract"]),
         ratio(tar["extract"]["wall"], var["extract"]["wall"]) + " faster"),
    ]
    for position in ("first", "middle", "last"):
        t, v = tar["select"][position], var["select"][position]
        rows.append((f"Extract one file ({position})", ms(t), ms(v),
                     ratio(t["wall"], v["wall"]) + " faster"))
    rows.append((
        "File size",
        f"{tar['size'] / 1e6:.1f} MB ({report['bytes'] / tar['size']:.2f}x)",
        f"{var['size'] / 1e6:.1f} MB ({report['bytes'] / var['size']:.2f}x)",
        f"{(1 - var['size'] / tar['size']) * 100:+.0f}% smaller".replace("+", ""),
    ))

    lines = [
        f"### {report['name']}: {report['files']:,} files, {mb:,.0f} MB",
        "",
        "| | tar + gzip | var | var vs tar |",
        "|---|---|---|---|",
    ]
    lines += [f"| {a} | {b} | {c} | {d} |" for a, b, c, d in rows]
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    main()
