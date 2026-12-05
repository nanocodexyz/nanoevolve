#!/usr/bin/env python3
"""nanoevolve's internal benchmark: how well does the search find good programs per evaluation?

  python3 bench/bench.py synthetic [--variants bench/variants.json] [--only a,b] [--seeds 6]
                         [--programs 60] [--bin target/release/nanoevolve] [--jobs 4] [--out results.json]
  python3 bench/bench.py packing --model claude-haiku-5-5 --harness claude [--programs 16] [--seeds 2]

The synthetic suite runs the real binary on throwaway repositories whose "program" is a vector in
src/x.json, with bench/synthetic/mock_agent.py standing in for coding agents, on test functions with
and without measurement noise. It measures the search machinery (selection, islands, confirmation,
model choice, deduplication) at no model cost, so engine changes can be A/B tested in minutes.

The packing suite runs real coding agents (nanocode exec by default) on circle packing, the
AlphaEvolve benchmark: 26 circles in the unit square, maximize the sum of radii (best known ~2.635,
baseline 2.167). It costs model calls, so it runs few programs and seeds.

Each variant is a set of manifest overrides (bench/variants.json), merged into the base manifest.
Metrics, averaged over seeds (with standard errors):
  final   noise-free score of the program nanoevolve reports as best (what a user gets)
  oracle  best noise-free score among all programs that passed (what the search found)
  curse   oracle - final: how far the reported best is from the best found (noise picks wrongly)
  auc     mean over evaluations of the best noise-free score so far (speed of progress)
  evals   evaluator runs, including confirmation runs (cost)
"""
import argparse, concurrent.futures as cf, json, math, os, shutil, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)

TASKS = {
    "rastrigin": {"env": {"BENCH_TASK": "rastrigin"}, "x0": [3.1, -2.7, 4.2, -3.9, 2.2, -4.4, 3.3, -1.8]},
    "rosenbrock": {"env": {"BENCH_TASK": "rosenbrock"}, "x0": [-1.9, 2.1, -1.5, 1.7, -2.2, 0.4]},
    "schwefel": {"env": {"BENCH_TASK": "schwefel"}, "x0": [1.2, -2.0, 0.5, 3.0, -1.1, 2.4]},
    "rastrigin-noisy": {"env": {"BENCH_TASK": "rastrigin", "BENCH_NOISE": "0.15"}, "x0": [3.1, -2.7, 4.2, -3.9, 2.2, -4.4, 3.3, -1.8]},
}


def merge(a, b):
    out = dict(a)
    for k, v in b.items():
        out[k] = merge(out[k], v) if isinstance(v, dict) and isinstance(out.get(k), dict) else v
    return out


REAL = {"packing": {"dir": "packing", "file": "pack.py"}}


def real_manifest(task, seed, programs, work, args):
    return {
        "name": "bench",
        "editable": ["src/"],
        "evaluator": ["./evaluate.py"],
        "task": "task.md",
        "models": [{"model": args.model, "harness": args.harness, "thinking": args.thinking}],
        "work_dir": work,
        "workers": 4,
        "islands": 2,
        "max_programs": programs,
        "agent_timeout_min": 20,
        "rng_seed": 7919 * (seed + 1),
        "guard": {"audit": "off", "keep_tests": False},
        "accuracy": {"confirm_runs": 1},
    }


def base_manifest(task, seed, programs, work):
    return {
        "name": "bench",
        "editable": ["src/"],
        "evaluator": ["./evaluate.py"],
        "task": "task.md",
        "agent": [sys.executable, os.path.join(HERE, "synthetic", "mock_agent.py"), "{model}", "{id}"],
        "models": [{"model": "small"}, {"model": "large"}],
        "work_dir": work,
        "workers": 4,
        "islands": 3,
        "max_programs": programs,
        "migrate_every": 10,
        "rng_seed": 7919 * (seed + 1),
        "env": dict(TASKS[task]["env"], MOCK_SEED=str(seed)),
        "guard": {"audit": "off", "keep_tests": False},
        "accuracy": {"confirm_runs": 2},
    }


def run_one(binary, task, variant, overrides, seed, programs, args):
    root = tempfile.mkdtemp(prefix=f"ne-bench-{task}-{variant}-{seed}-")
    try:
        repo = os.path.join(root, "repo")
        tdir = os.path.join(repo, "evolve", "t")
        os.makedirs(os.path.join(repo, "src"))
        os.makedirs(tdir)
        if task in REAL:
            spec = REAL[task]
            shutil.copy(os.path.join(HERE, spec["dir"], spec["file"]), os.path.join(repo, "src", spec["file"]))
            shutil.copy(os.path.join(HERE, spec["dir"], "evaluate.py"), os.path.join(tdir, "evaluate.py"))
            shutil.copy(os.path.join(HERE, spec["dir"], "task.md"), os.path.join(tdir, "task.md"))
            base = real_manifest(task, seed, programs, os.path.join(root, "state"), args)
        else:
            with open(os.path.join(repo, "src", "x.json"), "w") as f:
                f.write(json.dumps(TASKS[task]["x0"]) + "\n")
            shutil.copy(os.path.join(HERE, "synthetic", "evaluate.py"), os.path.join(tdir, "evaluate.py"))
            with open(os.path.join(tdir, "task.md"), "w") as f:
                f.write("Minimize the test function: higher score is better.\n")
            base = base_manifest(task, seed, programs, os.path.join(root, "state"))
        os.chmod(os.path.join(tdir, "evaluate.py"), 0o755)
        m = merge(base, overrides)
        with open(os.path.join(tdir, "nanoevolve.json"), "w") as f:
            json.dump(m, f, indent=1)
        git = ["git", "-c", "user.name=b", "-c", "user.email=b@b"]
        subprocess.run(["git", "init", "-q", "-b", "main"], cwd=repo, check=True)
        subprocess.run(["git", "add", "-A"], cwd=repo, check=True)
        subprocess.run(git + ["commit", "-qm", "init"], cwd=repo, check=True)
        p = subprocess.run([binary, tdir, "run"], cwd=repo, capture_output=True, text=True, timeout=4 * 3600)
        if p.returncode != 0:
            return {"error": p.stderr[-2000:]}
        if args.keep:
            dest = os.path.join(args.keep, f"{task}-{variant}-{seed}")
            shutil.rmtree(dest, ignore_errors=True)
            shutil.copytree(os.path.join(root, "state"), dest, ignore=shutil.ignore_patterns("slots", "scratch"), dirs_exist_ok=True)
        progs = [json.loads(l) for l in open(os.path.join(root, "state", "programs.jsonl")) if l.strip()]
        evals = sum(1 for f in os.listdir(os.path.join(root, "state", "programs")) for g in os.listdir(os.path.join(root, "state", "programs", f)) if g.startswith(("eval", "confirm", "champion")) and g.endswith(".json"))
        return summarize(progs, evals, real=task in REAL)
    finally:
        shutil.rmtree(root, ignore_errors=True)


def counts(p):
    return p["eval"]["ok"] and p["eval"].get("metrics", {}).get("audit", 0) < 1


def summarize(progs, evals, real=False):
    # Synthetic tasks know the noise-free value; for real tasks the confirmed score is the truth we have
    # (their programs can be nondeterministic, so a single run's value is not).
    if real:
        true = lambda p: p["eval"]["score"]
    else:
        true = lambda p: p["eval"].get("metrics", {}).get("true", float("-inf"))
    ok = [p for p in progs if counts(p)]
    best = max(ok, key=lambda p: p["eval"]["score"])
    oracle = max(true(p) for p in ok)
    so_far, curve = float("-inf"), []
    for p in progs:
        if counts(p):
            so_far = max(so_far, true(p))
        curve.append(so_far)
    return {"final": true(best), "oracle": oracle, "curse": oracle - true(best), "auc": sum(curve) / len(curve), "evals": evals, "programs": len(progs)}


def mean_se(xs):
    n = len(xs)
    m = sum(xs) / n
    se = math.sqrt(sum((x - m) ** 2 for x in xs) / (n - 1) / n) if n > 1 else 0.0
    return m, se


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("suite", choices=["synthetic", "packing"])
    ap.add_argument("--model", default="claude-haiku-5-5")
    ap.add_argument("--harness", default="claude")
    ap.add_argument("--thinking", default="medium")
    ap.add_argument("--keep", default="", help="copy each run's state (programs, logs) here")
    ap.add_argument("--variants", default=os.path.join(HERE, "variants.json"))
    ap.add_argument("--only", default="")
    ap.add_argument("--tasks", default="")
    ap.add_argument("--seeds", type=int, default=6)
    ap.add_argument("--programs", type=int, default=60)
    ap.add_argument("--bin", default=os.path.join(ROOT, "target", "release", "nanoevolve"))
    ap.add_argument("--jobs", type=int, default=max(1, (os.cpu_count() or 2) - 1))
    ap.add_argument("--out", default="")
    a = ap.parse_args()
    variants = json.load(open(a.variants))
    if a.only:
        variants = {k: v for k, v in variants.items() if k in a.only.split(",")}
    tasks = a.tasks.split(",") if a.tasks else (list(TASKS) if a.suite == "synthetic" else [a.suite])
    jobs = [(t, v, s) for t in tasks for v in variants for s in range(a.seeds)]
    results = {}
    with cf.ThreadPoolExecutor(a.jobs) as ex:
        futs = {ex.submit(run_one, a.bin, t, v, variants[v], s, a.programs, a): (t, v, s) for t, v, s in jobs}
        for f in cf.as_completed(futs):
            t, v, s = futs[f]
            r = f.result()
            if "error" in r:
                print(f"{t} {v} seed {s} failed: {r['error']}", file=sys.stderr)
                continue
            results.setdefault(t, {}).setdefault(v, []).append(r)
    keys = ["final", "oracle", "curse", "auc", "evals"]
    print(f"programs per run: {a.programs}, seeds: {a.seeds}\n")
    for t in tasks:
        print(f"## {t}\n\n| variant | " + " | ".join(keys) + " |\n|---|" + "---|" * len(keys))
        for v in variants:
            rs = results.get(t, {}).get(v, [])
            if not rs:
                continue
            cells = []
            for k in keys:
                m, se = mean_se([r[k] for r in rs])
                cells.append(f"{m:.3f} ± {se:.3f}" if k != "evals" else f"{m:.0f}")
            print(f"| {v} | " + " | ".join(cells) + " |")
        print()
    if a.out:
        json.dump({"args": vars(a), "results": results}, open(a.out, "w"), indent=1)


if __name__ == "__main__":
    main()
