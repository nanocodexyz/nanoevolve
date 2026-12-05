#!/usr/bin/env python3
"""Circle packing (the AlphaEvolve benchmark): 26 circles in the unit square, maximize the sum of radii.

src/pack.py must print 26 lines "x y r". The evaluator checks containment and overlap (tolerance
1e-9) and scores the sum of radii. The best published value is about 2.635.
"""
import json, math, subprocess, sys

mode, wt, scratch, out = sys.argv[1:5]
N = 26


def report(**kw):
    json.dump(kw, open(out, "w"))
    sys.exit(0)


try:
    p = subprocess.run([sys.executable, "-I", "src/pack.py"], cwd=wt, capture_output=True, text=True, timeout=120)
except subprocess.TimeoutExpired:
    report(ok=False, stage="timeout", score=0, feedback="src/pack.py took more than 120 s")
if p.returncode != 0:
    report(ok=False, stage="run", score=0, feedback=p.stderr[-3000:])
try:
    circles = [tuple(map(float, l.split())) for l in p.stdout.strip().splitlines()]
    assert len(circles) == N and all(len(c) == 3 for c in circles)
except Exception:
    report(ok=False, stage="parse", score=0, feedback=f"expected {N} lines 'x y r', got: {p.stdout[:500]!r}")
eps = 1e-9
for i, (x, y, r) in enumerate(circles):
    if not all(math.isfinite(v) for v in (x, y, r)):
        report(ok=False, stage="parse", score=0, feedback=f"circle {i} has a non-finite value: {(x, y, r)}")
    if r <= 0 or x - r < -eps or x + r > 1 + eps or y - r < -eps or y + r > 1 + eps:
        report(ok=False, stage="bounds", score=0, feedback=f"circle {i} ({x}, {y}, r={r}) is not inside the unit square")
for i in range(N):
    for j in range(i + 1, N):
        (x1, y1, r1), (x2, y2, r2) = circles[i], circles[j]
        if math.hypot(x1 - x2, y1 - y2) < r1 + r2 - eps:
            report(ok=False, stage="overlap", score=0, feedback=f"circles {i} and {j} overlap")
total = sum(c[2] for c in circles)
report(ok=True, stage="done", score=total, metrics={"true": total, "min_r": min(c[2] for c in circles)},
       feedback=f"valid packing, sum of radii {total:.6f} (best known about 2.635)")
