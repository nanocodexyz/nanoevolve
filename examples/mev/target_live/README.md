# target_live: Real Mainnet Live-Backrun Replay Benchmark

`examples/mev/target_live` evaluates `mevbot` against **real, recent Ethereum mainnet DEX backruns** captured directly from on-chain blocks, rather than only historical mega-volatility top-of-block (TOB) scenarios.

## Files

- `capture.py` — Scans recent mainnet blocks via an archive node (default `MEV_RPC` or `http://127.0.0.1:8545`, bypassing HTTP proxies via `urllib.request.ProxyHandler({})`) to find genuine on-chain DEX backrun pairs `(tx[i], tx[i+1])` where:
  - `tx[i]` succeeds, emits at least one DEX swap log (UniV2/V3/V4, Curve Stable/Crypto/TriCrypto, or Balancer V2), and does not pay `block.miner`,
  - `tx[i+1]` succeeds, is sent by a distinct sender, emits swap logs touching overlapping pools/tokens, and pays `coinbase_transfer + priority_fee >= 0.0001 ETH` (direct coinbase transfers verified via `debug_traceTransaction` `callTracer`).
  - Also captures regular retail zero-arb control swaps (no rival backrun touching the same pools) to measure false-positive rate and baseline planning latency.
- `scenarios.json` — Captured dataset of 12 diverse real mainnet backruns across 6 builders and multiple DEX venues (including anchor block `26595037` tx `7 -> 8`), plus 3 zero-arb control swaps.
- `evaluate.py` — Runs the untouched release `mevbot backtest` binary on every scenario in `scenarios.json` and scores:
  - **Detection rate**: fraction of real backruns where `mevbot` finds an EVM-verified profitable route,
  - **Rival-beating landing rate & net profit**: comparing our verified bid and extractable profit directly against each scenario's real on-chain `rival_builder_pay_wei` (reporting both actual-bid and optimal-bid landing),
  - **Control false-positive rate**: behavior on zero-arb retail swaps,
  - **Latency**: `p50`, `p99`, and `max` `plan_us` against `< 50ms` and `< 100ms` live targets.

## Usage

### Capture fresh scenarios

```bash
python3 examples/mev/target_live/capture.py \
  --rpc http://127.0.0.1:8545 \
  --start-block 26595000 --end-block 26595780 --stride 3 \
  --backruns 12 --controls 3
```

### Run standalone evaluation

```bash
python3 examples/mev/target_live/evaluate.py --rpc http://127.0.0.1:8545
```

### Run via `nanoevolve` evaluator protocol

```bash
MEV_RPC=http://127.0.0.1:8545 \
  ./examples/mev/target_live/evaluate.py full . /tmp/live-scratch /tmp/live-out.json
```

## Measurement Integrity

Per repo `AGENTS.md`:
- Every attempted scenario stays in the denominator; errors and timeouts are counted as failures and broken down by error class.
- `scenarios.json`, `evaluate.py`, and scoring rules are never mutated by optimization runs.
- Baseline numbers below were measured on untouched HEAD `4880dba`.
## Measured Baseline (HEAD `4880dba`)

Evaluated via `python3 examples/mev/target_live/evaluate.py` across all 15 scenarios (12 real mainnet backruns + 3 zero-arb controls, 0 errors):

| Metric | Value |
| :--- | :--- |
| Attempted / Errors | 15 / 0 |
| Detection rate (EVM-verified backruns) | 4 / 12 (33.3%) |
| Actual-bid landing rate (beats real rival) | 3 / 12 (25.0%) — **0.029492 ETH** net |
| Optimal-bid landing rate (beats real rival) | 4 / 12 (33.3%) — **0.106371 ETH** net |
| Verified gross / net ETH | 0.191415 ETH gross / 0.030023 ETH net |
| Sum of real rival builder payments | 0.107352 ETH |
| Zero-arb control false positives | 0 / 3 (0.0%) |
| `plan_us` p50 / p99 / max | 50,060 us / 632,538 us / 632,538 us (<50ms p99: FAIL, <100ms p99: FAIL) |

