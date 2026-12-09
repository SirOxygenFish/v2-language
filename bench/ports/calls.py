def add(a, b): return a + b
def scale(x, by=2, plus=0): return x * by + plus
s = 0
for i in range(1000000):
    s = add(s, i % 7)
    s = s + scale(i % 5, plus=1)
print(s)
