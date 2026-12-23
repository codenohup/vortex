# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: Copyright the Vortex contributors

"""Run serial base/head scan pairs against the same generated objects."""

import argparse
import csv
import re
import statistics
import subprocess
import tempfile
from collections import defaultdict
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("work", type=Path, help="directory populated by prepare.sh")
parser.add_argument("--s3", help="s3://bucket/prefix containing the generated files")
size = parser.add_mutually_exclusive_group()
size.add_argument("--chunks", type=int, choices=[1, 16, 64, 256], default=1, help="one smoke test")
size.add_argument("--full", action="store_true", help="run both rounds, including large files")
args = parser.parse_args()
if args.s3 is not None and not re.fullmatch(r"s3://[^/?#@\s]+/[^?#\s]+", args.s3):
    parser.error("--s3 expects s3://bucket/prefix without credentials or query parameters")

work = args.work.resolve()
backend = "s3" if args.s3 else "memory"
out = Path(tempfile.mkdtemp(prefix=backend + "-", dir=work))
print(f"Results: {out}", flush=True)
samples, warmups = (24, 2) if args.full else (1, 1)
revisions = ("base", "head")
tags = "backend chunks predicate delay_ms coalescing projection case".split()
fields = "us bytes requests codes_read dict_read code_polls rows batches ranges".split()
groups = defaultdict(list)


def conditions(chunks, run):
    delay = 0 if args.s3 else 4
    yield "list_contains", delay, "on"
    if args.full and chunks == 64 and run == 1:
        yield "in_list", delay, "on"
        if not args.s3:
            yield "list_contains", 0, "on"
        yield "list_contains", delay, "off"
        yield "none", delay, "on"


def measure(chunks, run, fp):
    name = f"fixture-{chunks}"
    fixture = work / "fixtures" / name
    path = f"{args.s3.rstrip('/')}/{name}.vortex" if args.s3 else fixture.with_suffix(".vortex")
    expected = fixture.with_suffix(".txt").read_text().strip()
    order = revisions if run == 1 else revisions[::-1]
    workers = {}
    try:
        for rev in order:
            binary = work / rev / "target/release/examples/dict_filter"
            log = out / f"run{run}-{rev}-{chunks}.log"
            with log.open("w") as stderr:
                worker = subprocess.Popen(
                    [binary, str(chunks), path, backend], stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE, stderr=stderr, text=True, bufsize=1,
                )
            workers[rev] = worker
            if worker.stdout.readline().strip() != expected:
                raise RuntimeError(f"Open failed or fixture mismatch. See {log}")
        writer = csv.writer(fp)
        for pred, delay, coalesce in conditions(chunks, run):
            for col in ("city", "age"):
                for mode in (("all",) if pred == "none" else ("miss", "hit")):
                    key = (backend, chunks, pred, delay, coalesce, col, mode)
                    print(f"run {run}", *key, flush=True)
                    for pair in range(1 - warmups, samples + 1):
                        pair_order = order if pair % 2 else order[::-1]
                        for i, rev in enumerate(pair_order, start=1):
                            worker = workers[rev]
                            print(pred, col, mode, delay, coalesce, file=worker.stdin, flush=True)
                            row = worker.stdout.readline().split()
                            if len(row) != len(fields) + 1 or row[0] != "scan":
                                raise RuntimeError(f"Scan failed. See {out}/run{run}-{rev}-{chunks}.log")
                            writer.writerow([*key, run, pair, i, rev, *row[1:]])
                            if pair > 0:
                                groups[key + (rev,)].append(dict(zip(fields[:-1], map(int, row[1:-1]))))
                    fp.flush()
    finally:
        for worker in workers.values():
            worker.stdin.close()
        codes = [worker.wait() for worker in workers.values()]
    if any(codes):
        raise RuntimeError(f"Worker exited unsuccessfully. See {out}")


with (out / "samples.csv").open("w", newline="") as fp:
    csv.writer(fp).writerow(tags + ["run", "pair", "order", "revision"] + fields)
    rounds = [[1, 16, 64, 256], [256, 64, 16, 1]] if args.full else [[args.chunks]]
    for run, sizes in enumerate(rounds, start=1):
        for chunks in sizes:
            measure(chunks, run, fp)

with (out / "summary.csv").open("w", newline="") as fp:
    writer = csv.writer(fp)
    metrics = fields[1:-1]
    writer.writerow(tags + ["revision", "n", "p50_ms", "p95_ms"] + metrics)
    for key, scans in groups.items():
        times = [scan["us"] / 1000 for scan in scans]
        p95 = statistics.quantiles(times, n=100, method="inclusive")[94] if args.full else ""
        medians = [statistics.median(scan[m] for scan in scans) for m in metrics]
        writer.writerow([*key, len(times), statistics.median(times), p95, *medians])
print(f"Summary: {out}/summary.csv")
