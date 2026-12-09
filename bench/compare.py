"""V2 next to Python, Node and C: wall-time medians of the benchmarks (ROADMAP Phase 9).

    python3 bench/compare.py V2_BINARY [RUNS] [NAME ...]

Each benchmark runs once uncounted, then RUNS times (default 5), as `v2 NAME.v2`, as the program `v2 build` makes of
it (built once, in a temp folder), and as its ports in bench/ports when they exist and the tool
is installed: NAME.py with python3, NAME.js with node, NAME.c built with `cc -O2`. One table of
medians in ms; the last column is v2's time over Python's. Every output is compared with `v2`'s;
a difference is printed under the table (Node writes 3.0 as 3, so jsonio's length differs).
"""
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
V2 = os.path.abspath(sys.argv[1])
RUNS = int(sys.argv[2]) if len(sys.argv) > 2 else 5
ALL = ["fib", "loop", "while", "primes", "floats", "calls", "closures", "lists", "dicts", "strings", "errors", "text", "jsonio"]
names = sys.argv[3:] or ALL


def median_ms(cmd, cwd):
    times, out = [], None
    # One run first, not counted: V2 compiles hot number code in the background and keeps it in
    # ~/.v2/cache/native (INTERNALS 5.14), and builds a script without blocks into a program in
    # ~/.v2/cache/run that later runs are (23.5), so a script's later runs are the ones timed,
    # after the compiles and builds the first one started have finished.
    subprocess.run(cmd, cwd=cwd, capture_output=True)
    time.sleep(0.2)
    runs = os.path.join(os.path.expanduser("~"), ".v2", "cache", "run")
    deadline = time.time() + 60
    while time.time() < deadline and os.path.isdir(runs) and any(f.endswith(".lock") for f in os.listdir(runs)):
        time.sleep(0.05)
    for _ in range(RUNS):
        start = time.perf_counter()
        p = subprocess.run(cmd, cwd=cwd, capture_output=True)
        times.append(time.perf_counter() - start)
        if p.returncode != 0:
            sys.exit(f"{' '.join(cmd)}: exit {p.returncode}: {p.stderr.decode(errors='replace')[:500]}")
        out = p.stdout
    return statistics.median(times) * 1000, out


tmp = tempfile.mkdtemp(prefix="v2compare-")
cols = ["v2", "built", "python", "node", "C"]
print(f"{'':10}" + "".join(f"{c:>10}" for c in cols) + f"{'v2/python':>11}", flush=True)
notes = []
try:
    for name in names:
        row = {}
        ref = None
        row["v2"], ref = median_ms([V2, name + ".v2"], HERE)
        shutil.copy(os.path.join(HERE, name + ".v2"), tmp)
        b = subprocess.run([V2, "build", name + ".v2"], cwd=tmp, capture_output=True)
        if b.returncode == 0:
            row["built"], out = median_ms([os.path.join(tmp, name)], HERE)
            if out != ref:
                notes.append(f"{name}: built printed {out[:80]!r}")
        ports = os.path.join(HERE, "ports", name)
        tools = [("python", ".py", ["python3"]), ("node", ".js", ["node"])]
        for col, ext, cmd in tools:
            if os.path.exists(ports + ext) and shutil.which(cmd[0]):
                row[col], out = median_ms(cmd + [ports + ext], HERE)
                if out != ref:
                    notes.append(f"{name}: {col} printed {out[:80]!r}, v2 {ref[:80]!r}")
        if os.path.exists(ports + ".c") and shutil.which("cc"):
            exe = os.path.join(tmp, name + "_c")
            if subprocess.run(["cc", "-O2", "-o", exe, ports + ".c"]).returncode == 0:
                row["C"], out = median_ms([exe], HERE)
                if out != ref:
                    notes.append(f"{name}: C printed {out[:80]!r}, v2 {ref[:80]!r}")
        ratio = f"{row['v2'] / row['python']:11.2f}" if "python" in row else ""
        print(f"{name:10}" + "".join(f"{row[c]:10.1f}" if c in row else f"{'-':>10}" for c in cols) + ratio, flush=True)
finally:
    shutil.rmtree(tmp, ignore_errors=True)
for n in notes:
    print("note:", n)
