import json
n = 30000
records = [{"id": i, "name": f"user{i}", "score": i % 97 * 1.5, "tags": ["a", "b", str(i % 10)], "active": i % 3 == 0} for i in range(n)]
text = json.dumps(records, separators=(",", ":"))
back = json.loads(text)
total = 0.0
active = 0
for r in back:
    total += r["score"]
    if r["active"]:
        active += 1
print(len(text), len(back), total, active, back[n - 1]["name"])
