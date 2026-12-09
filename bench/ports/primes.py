def count_primes(limit):
    count = 0
    for n in range(2, limit):
        prime = 1
        d = 2
        while d * d <= n:
            if n % d == 0:
                prime = 0
                break
            d += 1
        count += prime
    return count
print(count_primes(100000))
