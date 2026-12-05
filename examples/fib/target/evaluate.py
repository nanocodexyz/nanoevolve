#!/usr/bin/env python3
"""Evaluator for the fib example: ./evaluate.py <mode> <worktree> <scratch> <out.json>.

Gates first (exact output for every case), then timing: each case runs three times and keeps the
fastest. The baseline's times are recorded once (mode prepare) in the run's work dir, and the score is
the geometric mean speedup over them.
"""
import json, math, os, subprocess, sys, time

mode, worktree, scratch, out = sys.argv[1:5]
program = os.path.join(worktree, "examples/fib/src/fib.py")
cases = {"n24": 24, "n28": 28, "n30": 30}
expect = {24: 46368, 28: 317811, 30: 832040}
baseline_file = os.path.join(os.environ["NE_WORK_DIR"], "fib-baseline-times.json")


def report(**fields):
    with open(out, "w") as f:
        json.dump(fields, f)
    sys.exit(0)


times = {}
for name, n in cases.items():
    best = math.inf
    for _ in range(1 if mode == "check" else 3):
        t = time.perf_counter()
        r = subprocess.run([sys.executable, "-I", program, str(n)], capture_output=True, text=True, timeout=300)
        dt = time.perf_counter() - t
        if r.returncode != 0 or r.stdout.strip() != str(expect[n]):
            report(ok=False, stage="correctness", score=0,
                   feedback=f"fib({n}) printed {r.stdout.strip()!r}, want {expect[n]}; stderr: {r.stderr[-2000:]}")
        best = min(best, dt)
    times[name] = best
if mode == "check":
    report(ok=True, stage="check", score=0, feedback="every case printed the right answer")
if mode == "prepare":
    with open(baseline_file, "w") as f:
        json.dump(times, f)
base = json.load(open(baseline_file))
speedups = {k: base[k] / times[k] for k in times}
score = math.exp(sum(math.log(v) for v in speedups.values()) / len(speedups))
report(ok=True, stage="done", score=score, scenarios=speedups,
       metrics={f"secs_{k}": v for k, v in times.items()},
       feedback="best of 3, seconds: " + ", ".join(f"{k} {v:.4f} ({speedups[k]:.2f}x)" for k, v in times.items()))
