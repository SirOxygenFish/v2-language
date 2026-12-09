n = 300000
vocab = ["the", "quick", "brown", "fox", "jumps", "over", "lazy", "dog", "Glue", "Language", "fast", "slow", "code", "data", "line", "Word"]
seed = 12345
lines = []
words = []
for i in range(n):
    seed = (seed * 1103515245 + 12345) % 2147483648
    words.append(vocab[seed % len(vocab)])
    if len(words) == 12:
        lines.append(" ".join(words) + ".")
        words = []
text = "\n".join(lines)
counts = {}
longest = ""
for line in text.splitlines():
    for w in line.replace(".", "").lower().split():
        counts[w] = counts.get(w, 0) + 1
        if len(w) > len(longest):
            longest = w
names = sorted(f"{k}={v}" for k, v in counts.items())
print(len(text), len(counts), longest, names[0], names[-1])
