# Goal

Make `examples/fib/src/fib.py` print fib(n) faster, for the sizes the benchmark uses and in general.

# Rules

- The program prints exactly the decimal fib(n) for every n >= 0.
- No hard-coded answers, lookup tables of results, or caches kept between runs.
- Standard library only.

# Scoring

The geometric mean speedup over the baseline's best-of-3 wall time on three sizes of n.
