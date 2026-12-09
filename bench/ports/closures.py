n = 200000
def make(i):
    k = i
    ops = {"add": lambda a: a + k}
    return ops["add"](1)
def twice(xs):
    return list(map(lambda x: x * 2, xs))
s = 0
for i in range(n):
    s = s + make(i) + twice([i, 1])[0]
def counter():
    c = 0
    def inc():
        nonlocal c
        c = c + 1
        return c
    return inc
for i in range(int(n / 2)):
    c = counter()
    c()
print(s)
