#!/usr/bin/env python3
"""A cheap stand-in for a coding agent, for benchmarking the search itself.

It edits src/x.json the way a mutation operator would: uniform crossover with a vector parsed from an
inspiration's diff in the prompt (when there is one), then a Gaussian step on a random subset of the
coordinates. The model name picks the step size, so a model bandit has something to learn.
Usage: mock_agent.py <model> <id>; the prompt arrives on stdin.
"""
import json, os, random, re, sys

prompt = sys.stdin.read()
model = sys.argv[1] if len(sys.argv) > 1 else ""
pid = int(sys.argv[2]) if len(sys.argv) > 2 else 0
rng = random.Random(int(os.environ.get("MOCK_SEED", "0")) * 1_000_003 + pid)
x = json.load(open("src/x.json"))
sigma = {"tiny": 0.03, "small": 0.15, "large": 1.2}.get(model, 0.4)
if "radical rewrite" in prompt:
    sigma *= 3
vecs = []
for block in re.findall(r"# Inspiration: program \d+.*?~~~diff\n(.*?)\n~~~", prompt, re.S):
    m = re.search(r"^\+(\[.*\])\s*$", block, re.M)
    if m:
        vecs.append(json.loads(m.group(1)))
note = ""
if vecs and rng.random() < 0.5:
    v = rng.choice(vecs)
    x = [a if rng.random() < 0.5 else b for a, b in zip(x, v)]
    note = " after crossover"
k = max(1, int(len(x) * rng.random() * 0.5))
for i in rng.sample(range(len(x)), k):
    x[i] = max(-5.12, min(5.12, x[i] + rng.gauss(0, sigma)))
with open("src/x.json", "w") as fh:
    fh.write(json.dumps([round(v, 5) for v in x]) + "\n")
print(f"step {k} coordinates by sigma {sigma}{note}")
