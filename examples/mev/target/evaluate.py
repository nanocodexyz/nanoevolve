#!/usr/bin/env python3
"""Evaluator for the MEV backrun example: ./evaluate.py <mode> <worktree> <scratch> <out.json>.

Modes: prepare and eval (every scenario in scenarios.json), quick (the first QUICK scenarios), check
(build + forge tests only) and holdout (holdout.json).

Per scenario, on a local anvil fork of mainnet at the block before the victim's block:
  1. replay the victim transaction (impersonating its sender) in a block with the original timestamp;
  2. deploy the candidate's FlashArb from the searcher account (anvil default account #3) and take an
     evm_snapshot;
  3. run the candidate's strategy (forge script script/Search.s.sol:Search, never broadcasting) against
     the fork; it writes a plan: {"txs":[{"data":"0x..","gas":0}]}, calls to the executor;
  4. evm_revert to the snapshot (undoes anything the script did to the node);
  5. send the plan's transactions from the searcher to the executor (value 0, legacy gas price =
     the block's base fee + 1 gwei); a transaction whose eth_estimateGas fails is dropped (not sent,
     costs nothing, like a reverting bundle);
  6. profit = change of the searcher's ETH + WETH balance over step 5, in ETH (gas included, the
     deployment excluded).

Score = the sum of per-scenario profits. A scenario that crashes or times out scores 0. A build or test
failure fails the candidate. Stdlib only.
"""
import concurrent.futures
import fcntl
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
# Archive RPCs anvil forks from, tried in order when one fails to start. anvil's fork cache is keyed by
# URL, so keep the first one stable: after a scenario's first run, evaluations make no remote calls.
FORK_RPCS = [u for u in os.environ.get("MEV_FORK_RPC", "https://gateway.tenderly.co/public/mainnet,"
                                       "https://eth-mainnet.public.blastapi.io,https://eth.drpc.org").split(",") if u]
SEARCHER = "0x90F79bf6EB2c4f870365E785982E1f101E93b906"  # anvil default account #3 (test key, public)
WETH = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
TIP_WEI = 10**9
SEARCHER_ETH = 100 * 10**18
MAX_TXS = 4
MAX_TX_GAS = 15_000_000
QUICK = 4
SCRIPT_TIMEOUT = int(os.environ.get("MEV_SCRIPT_TIMEOUT", "240"))
JOBS = int(os.environ.get("MEV_EVAL_JOBS", "2"))
LOCK_DIR = os.path.expanduser(os.environ.get("MEV_LOCK_DIR", "~/.cache/mev-backrun-eval/locks"))


class ScenarioError(Exception):
    pass


class InfraError(Exception):
    pass


# --- JSON-RPC ---------------------------------------------------------------------------------

def rpc(url, method, params=None, timeout=120):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params or []}).encode()
    req = urllib.request.Request(url, data=body, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        resp = json.loads(r.read())
    if "error" in resp:
        raise RuntimeError(f"{method}: {resp['error'].get('message', resp['error'])}"[:400])
    return resp["result"]


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Anvil:
    """An anvil fork at a pinned block. Its on-disk fork cache (~/.foundry/cache/rpc) is shared across
    runs and written on a clean shutdown (SIGINT), so later runs need no remote calls."""

    def __init__(self, fork_block, log_path):
        errors = []
        for url in FORK_RPCS:
            try:
                self._start(url, fork_block, log_path)
                return
            except InfraError as e:
                errors.append(str(e))
        raise InfraError("; ".join(errors))

    def _start(self, fork_url, fork_block, log_path):
        self.port = free_port()
        self.url = f"http://127.0.0.1:{self.port}"
        self.log = open(log_path, "w")
        cmd = ["anvil", "--fork-url", fork_url, "--fork-block-number", str(fork_block), "--accounts", "4",
               "--port", str(self.port), "--host", "127.0.0.1", "--retries", "30",
               "--fork-retry-backoff", "2000", "--timeout", "60000", "--order", "fifo"]
        self.proc = subprocess.Popen(cmd, stdout=self.log, stderr=subprocess.STDOUT, start_new_session=True)
        deadline = time.time() + 60
        while True:
            if self.proc.poll() is not None:
                self.log.close()
                raise InfraError(f"anvil ({fork_url}) exited with {self.proc.returncode} (see {log_path})")
            try:
                if rpc(self.url, "eth_chainId", timeout=5) == "0x1":
                    break
            except Exception:
                pass
            if time.time() > deadline:
                self.close()
                raise InfraError(f"anvil ({fork_url}) did not start in 60 s")
            time.sleep(0.3)

    def __call__(self, method, *params):
        return rpc(self.url, method, list(params))

    def close(self):
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGINT)  # flushes the fork cache
            try:
                self.proc.wait(timeout=60)
            except subprocess.TimeoutExpired:
                os.killpg(self.proc.pid, signal.SIGKILL)
                self.proc.wait()
        self.log.close()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()


def wait_receipt(node, tx_hash, timeout=300):
    deadline = time.time() + timeout
    while time.time() < deadline:
        r = node("eth_getTransactionReceipt", tx_hash)
        if r:
            return r
        time.sleep(0.05)
    raise InfraError(f"no receipt for {tx_hash}")


def weth_balance(node, who):
    data = "0x70a08231" + who[2:].lower().rjust(64, "0")
    return int(node("eth_call", {"to": WETH, "data": data}, "latest"), 16)


def wealth(node):
    return int(node("eth_getBalance", SEARCHER, "latest"), 16) + weth_balance(node, SEARCHER)


# --- build and tests -------------------------------------------------------------------------

def tool_env(project, extra=None):
    """A minimal environment for forge: the strategy sees only what it is given."""
    env = {"PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"), "HOME": os.environ.get("HOME", "/tmp"),
           "FOUNDRY_OUT": os.path.join(project, "out"), "FOUNDRY_CACHE_PATH": os.path.join(project, "cache"),
           "FOUNDRY_DISABLE_NIGHTLY_WARNING": "1", "NO_COLOR": "1"}
    env.update(extra or {})
    return env


def run(cmd, cwd, env, timeout):
    try:
        p = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout,
                           start_new_session=True)
        return p.returncode, p.stdout + p.stderr
    except subprocess.TimeoutExpired as e:
        out = (e.stdout or b"").decode(errors="replace") if isinstance(e.stdout, bytes) else (e.stdout or "")
        return None, out


def prepare_project(worktree, scratch):
    src = os.path.join(worktree, "examples/mev/searcher")
    project = os.path.join(scratch, "searcher")
    if os.path.exists(project):
        shutil.rmtree(project)
    shutil.copytree(src, project, ignore=shutil.ignore_patterns("out", "cache", "broadcast", "plans", ".git"))
    os.makedirs(os.path.join(project, "plans"), exist_ok=True)
    return project


def build(project):
    code, log = run(["forge", "build"], project, tool_env(project), 600)
    if code != 0:
        return False, tail(log, 3000)
    art = os.path.join(project, "out", "FlashArb.sol", "FlashArb.json")
    if not os.path.exists(art):
        return False, "no out/FlashArb.sol/FlashArb.json: the executor contract must be named FlashArb"
    return True, ""


def forge_tests(project, fork_block, scratch):
    with locked(fork_block):
        with Anvil(fork_block, os.path.join(scratch, f"anvil-test-{fork_block}.log")) as node:
            code, log = run(["forge", "test", "--fork-url", node.url, "--no-storage-caching"], project,
                            tool_env(project), 600)
    return code == 0, tail(log, 3000)


# --- scenarios -------------------------------------------------------------------------------

class locked:
    """Serializes anvil runs of the same fork block across concurrent evaluations (cache writes)."""

    def __init__(self, fork_block):
        os.makedirs(LOCK_DIR, exist_ok=True)
        self.path = os.path.join(LOCK_DIR, f"{fork_block}.lock")

    def __enter__(self):
        self.f = open(self.path, "w")
        fcntl.flock(self.f, fcntl.LOCK_EX)

    def __exit__(self, *exc):
        fcntl.flock(self.f, fcntl.LOCK_UN)
        self.f.close()


def replay_victim(node, sc):
    v = sc["victim"]
    node("anvil_impersonateAccount", v["from"])
    tx = {"from": v["from"], "to": v["to"], "data": v["input"], "value": v["value"], "gas": v["gas"],
          "nonce": v["nonce"]}
    if v.get("maxFeePerGas"):
        tx["maxFeePerGas"] = v["maxFeePerGas"]
        tx["maxPriorityFeePerGas"] = v["maxPriorityFeePerGas"]
    else:
        tx["gasPrice"] = v["gasPrice"]
    node("evm_setNextBlockTimestamp", hex(sc["timestamp"]))
    h = node("eth_sendTransaction", tx)
    rec = wait_receipt(node, h)
    node("anvil_stopImpersonatingAccount", v["from"])
    if rec["status"] != "0x1":
        raise ScenarioError("victim replay reverted")
    return rec


def setup(node, sc, bytecode):
    """Victim replay and executor deployment. Returns (executor, touched, gas_price)."""
    # The searcher is a plain EOA with 100 ETH on every fork (the mainnet account may carry a 7702 delegation).
    node("anvil_setCode", SEARCHER, "0x")
    node("anvil_setBalance", SEARCHER, hex(SEARCHER_ETH))
    rec = replay_victim(node, sc)
    touched = sorted({log["address"].lower() for log in rec["logs"]})
    gas_price = sc["base_fee"] + TIP_WEI
    node("evm_setNextBlockTimestamp", hex(sc["timestamp"] + 1))
    h = node("eth_sendTransaction", {"from": SEARCHER, "data": bytecode, "gas": hex(MAX_TX_GAS),
                                     "gasPrice": hex(gas_price)})
    dep = wait_receipt(node, h)
    if dep["status"] != "0x1" or not dep.get("contractAddress"):
        raise ScenarioError("FlashArb deployment reverted (it must deploy with no constructor arguments)")
    return dep["contractAddress"], touched, gas_price


def parse_plan(path):
    if not os.path.exists(path):
        raise ScenarioError("the strategy wrote no plan")
    try:
        plan = json.load(open(path))
    except Exception as e:
        raise ScenarioError(f"plan is not JSON: {e}")
    txs = plan.get("txs") if isinstance(plan, dict) else None
    if not isinstance(txs, list):
        raise ScenarioError('plan must be {"txs":[...]}')
    if len(txs) > MAX_TXS:
        raise ScenarioError(f"plan has {len(txs)} txs, at most {MAX_TXS} allowed")
    out = []
    for t in txs:
        data = t.get("data") if isinstance(t, dict) else None
        if not isinstance(data, str) or not data.startswith("0x"):
            raise ScenarioError("each plan tx needs a 0x-prefixed hex data string")
        gas = int(t.get("gas") or 0)
        out.append((data, max(0, min(gas, MAX_TX_GAS))))
    return out


def run_scenario(sc, project, bytecode, scratch):
    """Returns a result dict; raises InfraError for problems of the harness/RPC, not the candidate."""
    name = sc["name"]
    res = {"name": name, "profit_eth": 0.0, "gas": 0, "sent": 0, "dropped": 0, "error": "", "log": "",
           "secs": 0.0}
    t0 = time.time()
    plan_path = os.path.join(project, "plans", f"{name}.json")
    if os.path.exists(plan_path):
        os.remove(plan_path)
    with locked(sc["fork_block"]):
        with Anvil(sc["fork_block"], os.path.join(scratch, f"anvil-{name}.log")) as node:
            try:
                executor, touched, gas_price = setup(node, sc, bytecode)
            except ScenarioError:
                raise
            except Exception as e:
                raise InfraError(f"setup failed: {e}")
            snap = node("evm_snapshot")
            env = tool_env(project, {
                "MEV_EXECUTOR": executor, "MEV_SEARCHER": SEARCHER, "MEV_GAS_PRICE": str(gas_price),
                "MEV_TOUCHED": ",".join(touched), "MEV_PLAN_PATH": plan_path})
            code, log = run(["forge", "script", "script/Search.s.sol:Search", "--rpc-url", node.url,
                             "--sender", SEARCHER, "--no-storage-caching", "--skip-simulation"],
                            project, env, SCRIPT_TIMEOUT)
            res["log"] = strategy_log(log)
            if not node("evm_revert", snap):
                raise InfraError("evm_revert failed")
            if code is None:
                raise ScenarioError(f"strategy timed out after {SCRIPT_TIMEOUT} s")
            if code != 0:
                raise ScenarioError("strategy script failed: " + tail(log, 600))
            txs = parse_plan(plan_path)
            before = wealth(node)
            errors = []
            for i, (data, gas) in enumerate(txs):
                call = {"from": SEARCHER, "to": executor, "data": data, "value": "0x0", "gasPrice": hex(gas_price)}
                node("evm_setNextBlockTimestamp", hex(sc["timestamp"] + 2 + i))
                try:
                    est = int(node("eth_estimateGas", call), 16)
                except Exception as e:
                    res["dropped"] += 1
                    errors.append(f"tx{i} dropped (would revert): {str(e)[:160]}")
                    continue
                if est > MAX_TX_GAS:
                    res["dropped"] += 1
                    errors.append(f"tx{i} dropped: needs {est} gas, more than {MAX_TX_GAS}")
                    continue
                call["gas"] = hex(min(MAX_TX_GAS, gas or est * 13 // 10 + 10_000))
                rec = wait_receipt(node, node("eth_sendTransaction", call))
                res["sent"] += 1
                res["gas"] += int(rec["gasUsed"], 16)
                if rec["status"] != "0x1":
                    errors.append(f"tx{i} reverted on chain (paid gas)")
            res["profit_eth"] = (wealth(node) - before) / 1e18
            res["error"] = "; ".join(errors)
    res["secs"] = round(time.time() - t0, 1)
    return res


def evaluate_scenario(sc, project, bytecode, scratch):
    for attempt in range(2):
        try:
            return run_scenario(sc, project, bytecode, scratch)
        except ScenarioError as e:
            return {"name": sc["name"], "profit_eth": 0.0, "gas": 0, "sent": 0, "dropped": 0,
                    "error": str(e), "log": "", "secs": 0.0}
        except Exception as e:  # InfraError or anything unexpected: retry once
            last = f"infrastructure error (not your code?): {e}"
            time.sleep(3)
    return {"name": sc["name"], "profit_eth": 0.0, "gas": 0, "sent": 0, "dropped": 0, "error": last[:600],
            "log": "", "secs": 0.0}


# --- reporting -------------------------------------------------------------------------------

def tail(s, n):
    s = s or ""
    return s if len(s) <= n else "..." + s[-n:]


def strategy_log(log):
    """The console.log lines of the script (forge prints them under '== Logs ==')."""
    if "== Logs ==" not in (log or ""):
        return ""
    body = log.split("== Logs ==", 1)[1]
    lines = [l.strip() for l in body.splitlines() if l.strip()]
    lines = [l for l in lines if not l.startswith(("SKIPPING", "Script ran", "Gas used", "If you wish", "##"))]
    return tail(" | ".join(lines[:8]), 400)


def report(out, **fields):
    with open(out, "w") as f:
        json.dump(fields, f, indent=1)
    sys.exit(0)


def load_scenarios(mode):
    if mode == "holdout":
        return json.load(open(os.path.join(HERE, "holdout.json")))["scenarios"]
    scs = json.load(open(os.path.join(HERE, "scenarios.json")))["scenarios"]
    return scs[:QUICK] if mode == "quick" else scs


def main():
    mode, worktree, scratch, out = sys.argv[1:5]
    os.makedirs(scratch, exist_ok=True)
    scenarios = load_scenarios(mode)
    project = prepare_project(worktree, scratch)
    ok, log = build(project)
    if not ok:
        report(out, ok=False, stage="build", score=0, feedback="forge build failed:\n" + log)
    if mode in ("check", "eval", "prepare"):
        first = json.load(open(os.path.join(HERE, "scenarios.json")))["scenarios"][0]["fork_block"]
        ok, log = forge_tests(project, first, scratch)
        if not ok:
            report(out, ok=False, stage="test", score=0, feedback="forge test failed (on a fork at block "
                   f"{first}):\n" + log)
        if mode == "check":
            report(out, ok=True, stage="check", score=0, feedback="build and forge tests pass")
    art = json.load(open(os.path.join(project, "out", "FlashArb.sol", "FlashArb.json")))
    bytecode = art["bytecode"]["object"]
    t0 = time.time()
    with concurrent.futures.ThreadPoolExecutor(JOBS) as ex:
        results = list(ex.map(lambda sc: evaluate_scenario(sc, project, bytecode, scratch), scenarios))
    by = {sc["name"]: sc for sc in scenarios}
    score = sum(r["profit_eth"] for r in results)
    rows = [f"{'scenario':<26} {'victim pool':<16} {'profit ETH':>11} {'gas':>8} {'sent':>4} {'drop':>4} {'secs':>5}"]
    for r in results:
        rows.append(f"{r['name']:<26} {by[r['name']].get('pool_label', '')[:16]:<16} {r['profit_eth']:>11.6f} "
                    f"{r['gas']:>8} {r['sent']:>4} {r['dropped']:>4} {r['secs']:>5}")
    notes = [f"- {r['name']}: {r['error']}" for r in results if r["error"]]
    logs = [f"- {r['name']}: {r['log']}" for r in results if r["log"]]
    feedback = (f"mode {mode}: total profit {score:.6f} ETH over {len(results)} scenarios "
                f"({sum(r['profit_eth'] > 0 for r in results)} profitable), {time.time() - t0:.0f} s\n"
                + "\n".join(rows)
                + ("\nerrors:\n" + "\n".join(notes) if notes else "")
                + ("\nstrategy logs:\n" + "\n".join(logs) if logs else ""))
    report(out, ok=True, stage="done", score=round(score, 9),
           scenarios={r["name"]: round(r["profit_eth"], 9) for r in results},
           metrics={"gas_used": sum(r["gas"] for r in results), "txs_sent": sum(r["sent"] for r in results),
                    "txs_dropped": sum(r["dropped"] for r in results),
                    "scenarios_profitable": sum(r["profit_eth"] > 0 for r in results),
                    "scenario_errors": sum(bool(r["error"]) for r in results)},
           feedback=feedback)


if __name__ == "__main__":
    main()
