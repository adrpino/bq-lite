#!/usr/bin/env python3
"""Compare the benchmark times of two builds: compare_benches.py <base_bin> <head_bin> [name...]

The builds take turns on the same machine, so changes in its speed affect both. A benchmark
fails when it is slower than the limit in most rounds and also over all rounds. Each round
compares the median and the fastest sample and uses the smaller ratio: slower code changes
both, while noise often changes only one.
"""

from __future__ import annotations

import os
import re
import statistics
import subprocess
import sys
from typing import NamedTuple

ROUNDS = int(os.environ.get("BENCH_ROUNDS", "5"))
SAMPLES = int(os.environ.get("BENCH_SAMPLES", "15"))
FAIL_RATIO = float(os.environ.get("BENCH_FAIL_RATIO", "1.20"))
WARN_RATIO = float(os.environ.get("BENCH_WARN_RATIO", "1.10"))

UNIT_TO_MS = {"ns": 1e-6, "µs": 1e-3, "us": 1e-3, "ms": 1.0, "s": 1e3}
TIME = r"([0-9.]+)\s*(ns|µs|us|ms|s)\s*"
# ├─ name  fastest │ slowest │ median │ mean │ samples │ iters
ROW = re.compile(rf"^[├╰]─\s+(\S+)\s+{TIME}│\s*{TIME}│\s*{TIME}")


class Sample(NamedTuple):
    fastest: float
    median: float


def parse_samples(output: str) -> dict[str, Sample]:
    rows = (ROW.match(line.strip()) for line in output.splitlines())
    return {
        r[1]: Sample(float(r[2]) * UNIT_TO_MS[r[3]], float(r[6]) * UNIT_TO_MS[r[7]])
        for r in rows
        if r
    }


def run(binary: str, is_base: bool) -> dict[str, Sample]:
    env = dict(os.environ)
    if is_base:
        env["BENCH_SKIP_UNSUPPORTED"] = "1"
    args = ["--bench", "--color", "never", "--sample-count", str(SAMPLES), "--sample-size", "1", *sys.argv[3:]]
    done = subprocess.run([binary, *args], capture_output=True, text=True, env=env)
    samples = parse_samples(done.stdout)
    if done.returncode != 0 or not samples:
        sys.exit(f"{binary} failed ({done.returncode}):\n{done.stdout}\n{done.stderr}")
    return samples


def median_ms(samples: list[Sample]) -> float:
    return statistics.median(s.median for s in samples)


def judge(base: list[Sample], head: list[Sample]) -> tuple[float, str]:
    pairs = list(zip(base, head))
    ratios = [min(h.fastest / b.fastest, h.median / b.median) for b, h in pairs]
    ratio = statistics.median(ratios)
    slow_rounds = sum(r > FAIL_RATIO for r in ratios)
    if ratio > FAIL_RATIO and slow_rounds > len(base) // 2:
        return ratio, f"FAIL ({slow_rounds}/{len(base)} rounds)"
    if ratio > WARN_RATIO:
        return ratio, "warning: slower"
    if ratio < 1 / WARN_RATIO:
        return ratio, "faster"
    return ratio, "ok"


def main() -> int:
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    binaries = {"base": sys.argv[1], "head": sys.argv[2]}
    times: dict[str, dict[str, list[Sample]]] = {"base": {}, "head": {}}
    for number in range(ROUNDS):
        # The build that goes first changes every round.
        for side in ("base", "head") if number % 2 == 0 else ("head", "base"):
            print(f"round {number + 1}/{ROUNDS}: {side}", flush=True)
            for name, sample in run(binaries[side], side == "base").items():
                times[side].setdefault(name, []).append(sample)

    lines = [
        "### Benchmarks compared with the base branch",
        "",
        f"Medians of {ROUNDS} rounds. Fails above {FAIL_RATIO:.2f}x, warns above {WARN_RATIO:.2f}x.",
        "",
        "| Benchmark | Base | This PR | Ratio | Result |",
        "| --- | ---: | ---: | ---: | --- |",
    ]
    failed = []
    for name, head in times["head"].items():
        head_ms = f"{median_ms(head):.2f} ms"
        base = times["base"].get(name)
        if base is None:
            lines.append(f"| `{name}` | | {head_ms} | | new |")
            continue
        ratio, result = judge(base, head)
        if result.startswith("FAIL"):
            failed.append(name)
        lines.append(f"| `{name}` | {median_ms(base):.2f} ms | {head_ms} | {ratio:.2f}x | {result} |")

    report = "\n".join(lines) + "\n"
    print(report)
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a", encoding="utf-8") as file:
            file.write(report)
    if failed:
        print(f"Slower than the base branch: {', '.join(failed)}", file=sys.stderr)
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
