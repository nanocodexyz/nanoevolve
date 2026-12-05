# Goal

Pack 26 circles into the unit square so that the sum of their radii is as large as possible.

# Rules

- `src/pack.py` prints 26 lines `x y r`: every circle inside [0, 1]², no two overlapping (tolerance 1e-9).
- Standard library only; it must finish within 120 s. Computing the packing (optimization, search) inside `pack.py` is welcome; so are hard-coded coordinates you found.

# Scoring

The sum of the radii. The baseline grid scores 2.1667; the best published packing is about 2.635.
