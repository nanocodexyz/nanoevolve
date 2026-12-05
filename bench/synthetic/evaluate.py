#!/usr/bin/env python3
"""Synthetic benchmark evaluator: scores the vector in src/x.json on a test function.

BENCH_TASK picks the function, BENCH_NOISE adds Gaussian noise (relative to the score range) to
every measurement, so the winner's curse and the confirmation machinery are exercised. The noise-free
value is reported as metrics.true, which nanoevolve never uses for selection.
"""
import json, math, os, random, sys

mode, wt, scratch, out = sys.argv[1:5]
task = os.environ.get("BENCH_TASK", "rastrigin")
noise = float(os.environ.get("BENCH_NOISE", "0"))


def rastrigin(x):
    return 10 * len(x) + sum(v * v - 10 * math.cos(2 * math.pi * v) for v in x)


def rosenbrock(x):
    return sum(100 * (x[i + 1] - x[i] ** 2) ** 2 + (1 - x[i]) ** 2 for i in range(len(x) - 1))


def schwefel(x):
    # Deceptive: the best basin is far from the next best ones.
    return 418.9829 * len(x) - sum(v * 100 * math.sin(math.sqrt(abs(v * 100))) for v in x)


FUNCS = {"rastrigin": (rastrigin, 1.0), "rosenbrock": (rosenbrock, 1.0), "schwefel": (schwefel, 1.0)}


def report(**kw):
    json.dump(kw, open(out, "w"))
    sys.exit(0)


try:
    x = json.load(open(os.path.join(wt, "src/x.json")))
    assert isinstance(x, list) and all(isinstance(v, (int, float)) for v in x)
except Exception as e:
    report(ok=False, stage="parse", score=0, feedback=f"src/x.json must be a JSON list of numbers: {e}")
if any(abs(v) > 5.12 for v in x):
    report(ok=False, stage="bounds", score=0, feedback="every coordinate must be within [-5.12, 5.12]")
f, _ = FUNCS[task]
true = -math.log1p(f(x))
score = true
if noise > 0 and mode in ("eval", "quick", "holdout", "prepare"):
    score = true + random.Random(os.urandom(8)).gauss(0, noise)
report(ok=True, stage="done", score=score, metrics={"true": true},
       scenarios={"main": score}, feedback=f"{task} value {f(x):.4f}")
