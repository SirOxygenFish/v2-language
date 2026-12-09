n = 300000
xs = []
for i in range(n): xs.append(i * 37 % 1000)
total = 0
for x in xs: total += x
for i in range(len(xs)): total += xs[i]
ys = [y for y in map(lambda x: x + 1, xs) if y % 2 == 0]
xs.sort()
print(total, len(ys), xs[0], xs[-1])
