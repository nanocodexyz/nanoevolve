# Pack 26 circles in the unit square: print "x y r" per circle, maximizing the sum of radii.
N = 26
k = 6
r = 0.5 / k
out = []
for i in range(N):
    row, col = divmod(i, k)
    out.append((r + 2 * r * col, r + 2 * r * row, r))
for x, y, rad in out:
    print(f"{x:.12f} {y:.12f} {rad:.12f}")
