n = 300000
words = ["apple", "pear", "fig", "plum", "kiwi", "lime", "date"]
counts = {}
for i in range(n):
    w = words[i % len(words)]
    counts[w] = counts.get(w, 0) + 1
d = {}
for i in range(n): d[str(i % 5000)] = i
total = 0
for k, v in d.items(): total += v
print(counts["fig"], len(d), total)
