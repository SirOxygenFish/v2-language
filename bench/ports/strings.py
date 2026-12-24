# (In a function: Python copies a global string each time it grows.)
def main():
    n = 200000
    line = "alpha,beta,gamma,delta"
    out = 0
    log = ""
    for i in range(n):
        parts = line.split(",")
        word = parts[i % 4].upper()
        s = f"{word}-{i}"
        out += len(s.replace("-", "+").strip())
        if i % 10 == 0: log += s
    print(out, len(log))
main()
