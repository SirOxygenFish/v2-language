x = 0.0
y = 1.5
for i in range(5000000):
    x = x + y * 0.5
    if x > 1000.0:
        x = x - 1000.0
print(x)
