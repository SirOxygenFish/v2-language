n = 3000000
def check(i):
    if i % 100 == 0:
        raise ValueError(f"bad {i}")
    return i
ok = 0
bad = 0
for i in range(n):
    try:
        ok += check(i)
    except ValueError as e:
        bad += 1
print(ok, bad)
