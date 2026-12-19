"""Run programs with two V2 binaries (or one binary two ways) and compare stdout, stderr and the
exit code byte for byte (INTERNALS 5.12, 22.2; ROADMAP Phase 4).

    python3 bench/diff.py A B [options] [PATH ...]

A and B are v2 binaries (the same one twice with --env-b V2_TEST_NO_VM=1 compares the compiled
code with the walker, in a debug build). With --build-b, B (a debug build, which takes
V2_TEST_BUILD_OUT) builds each program with `v2 build` (23.4), next to it under a hidden name so
that script_dir() is its folder, and the built program runs in its place; the builds share one
cache (target/diff/build-home), so the runtime is compiled once. PATHs are .v2 files or folders searched for them
(default: tests/, without fixtures/ folders). --gen N adds N programs from bench/gen.py. With --root-a DIR, A
runs each program's copy at the same place under DIR (another checkout: the old tree when a change
rewrites the programs), and both trees' paths read $ROOT in the outputs.

Each program runs from its own folder, stdin from NAME.in or nothing, a fresh HOME per run (the
caches start empty), at most 8 at a time, each under a 3 GB address-space cap and a timeout. A
test whose `// platform:` header names only other platforms is left out, as tests/run.rs skips it.
Differences go to --out (default target/diff): one folder per program with both outputs.
"""
import argparse
import concurrent.futures
import os
import re
import resource
import shutil
import subprocess
import sys
import tempfile
import threading

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)


def programs(paths):
    for p in paths:
        if os.path.isfile(p):
            yield os.path.abspath(p)
            continue
        for d, dirs, files in os.walk(p):
            dirs[:] = sorted(x for x in dirs if x != "fixtures")
            for f in sorted(files):
                if f.endswith(".v2"):
                    yield os.path.abspath(os.path.join(d, f))


def header(path, key):
    """`// key: value` from the leading comments, as tests/run.rs reads them."""
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            for line in f:
                if not line.startswith("//"):
                    break
                text = line[2:].strip()
                if text.startswith(key + ":"):
                    return text[len(key) + 1:].strip()
    except OSError:
        pass
    return None


def cap():
    limit = 3 << 30
    resource.setrlimit(resource.RLIMIT_AS, (limit, limit))
    os.setsid()


def run(binary, path, extra_env, timeout, build_home=None, root=ROOT):
    home = tempfile.mkdtemp(prefix="v2diff-")
    env = dict(os.environ, HOME=home, USERPROFILE=home)
    for k in [k for k in env if k.startswith(("V2_ENGINE_", "V2_LANG_"))]:
        del env[k]
    env.update(extra_env)
    args = (header(path, "args") or "").split()
    cmd = [binary, os.path.basename(path)]
    built = None
    if build_home:
        built = os.path.join(os.path.dirname(path), f".{os.path.basename(path)}.diff-{os.getpid()}-{threading.get_ident()}")
        b = subprocess.run([binary, "build", os.path.basename(path)], cwd=os.path.dirname(path),
                           env=dict(env, HOME=build_home, USERPROFILE=build_home, V2_TEST_BUILD_OUT=built),
                           stdin=subprocess.DEVNULL, capture_output=True, timeout=600, preexec_fn=cap)
        if b.returncode != 0:
            shutil.rmtree(home, ignore_errors=True)
            if os.path.exists(built):
                os.remove(built)
            return b.stdout, b.stderr, b.returncode
        cmd = [built]
    stdin_path = path[:-3] + ".in"
    stdin = open(stdin_path, "rb") if os.path.exists(stdin_path) else subprocess.DEVNULL
    try:
        p = subprocess.Popen(cmd + args, cwd=os.path.dirname(path), env=env,
                             stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE, preexec_fn=cap)
        try:
            out, err = p.communicate(timeout=timeout)
            code = p.returncode
        except subprocess.TimeoutExpired:
            os.killpg(p.pid, 9)
            out, err = p.communicate()
            code = "timeout"
    finally:
        if stdin is not subprocess.DEVNULL:
            stdin.close()
        shutil.rmtree(home, ignore_errors=True)
        if built and os.path.exists(built):
            os.remove(built)
    # The temp home's and the run dir's names differ from run to run (20.3: v2-PID-random).
    def norm(b):
        return RUN_DIR.sub(b"$RUNDIR", b.replace(home.encode(), b"$HOME").replace(root.encode(), b"$ROOT"))
    return norm(out), norm(err), code


RUN_DIR = re.compile(rb"v2-[0-9]+-[0-9a-f]{16,}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("a")
    ap.add_argument("b")
    ap.add_argument("paths", nargs="*")
    ap.add_argument("--env-a", action="append", default=[], help="VAR=value for A's runs")
    ap.add_argument("--env-b", action="append", default=[], help="VAR=value for B's runs")
    ap.add_argument("--gen", type=int, default=0, help="also run this many generated programs")
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--only-gen", action="store_true", help="run the generated programs alone")
    ap.add_argument("--py", action="store_true", help="generated programs log Python objects' release")
    ap.add_argument("--build-b", action="store_true", help="B builds each program, which runs in its place (23.4)")
    ap.add_argument("--root-a", help="A runs each program's copy under this folder")
    ap.add_argument("--jobs", type=int, default=8)
    ap.add_argument("--timeout", type=float, default=60)
    ap.add_argument("--out", default=os.path.join(ROOT, "target", "diff"))
    o = ap.parse_args()
    o.a, o.b = os.path.abspath(o.a), os.path.abspath(o.b)
    env_a = dict(e.split("=", 1) for e in o.env_a)
    env_b = dict(e.split("=", 1) for e in o.env_b)
    files = [] if o.only_gen else list(programs(o.paths or [os.path.join(ROOT, "tests")]))
    # A test for another platform isn't run, as tests/run.rs skips it (it may leave files here):
    # `platform:` names any of windows, unix, linux and macos.
    here = {"windows": os.name == "nt", "unix": os.name != "nt", "linux": sys.platform.startswith("linux"), "macos": sys.platform == "darwin"}
    files = [f for f in files if any(here.get(n, False) for n in (header(f, "platform") or "unix windows").split())]
    if o.gen:
        sys.path.insert(0, HERE)
        import gen
        folder = os.path.join(o.out, "generated")
        shutil.rmtree(folder, ignore_errors=True)
        os.makedirs(folder)
        for i in range(o.gen):
            path = os.path.join(folder, f"g{o.seed}_{i:05}.v2")
            with open(path, "w", encoding="utf-8") as f:
                f.write(gen.program(o.seed * 1_000_003 + i, o.py))
            files.append(path)
    shutil.rmtree(os.path.join(o.out, "differ"), ignore_errors=True)

    build_home = None
    if o.build_b:
        build_home = os.path.join(o.out, "build-home")
        os.makedirs(build_home, exist_ok=True)

    root_a = os.path.abspath(o.root_a) if o.root_a else ROOT

    def one(path):
        a = run(o.a, os.path.join(root_a, os.path.relpath(path, ROOT)), env_a, o.timeout, root=root_a)
        b = run(o.b, path, env_b, o.timeout, build_home)
        return path, a, b

    differ = 0
    with concurrent.futures.ThreadPoolExecutor(o.jobs) as pool:
        for n, (path, a, b) in enumerate(pool.map(one, files), 1):
            if a == b:
                continue
            # Both stopped by the timeout: how far each got is timing, not a difference.
            if a[2] == b[2] == "timeout":
                print(f"NOTE {os.path.relpath(path, ROOT)}: both timed out", flush=True)
                continue
            # Lines several processes write to stderr may interleave either way (a worker's
            # forked children): the same lines in another order is only noted.
            if a[0] == b[0] and a[2] == b[2] and sorted(a[1].splitlines()) == sorted(b[1].splitlines()):
                print(f"NOTE {os.path.relpath(path, ROOT)}: stderr lines in another order", flush=True)
                continue
            differ += 1
            rel = os.path.relpath(path, ROOT)
            name = (os.path.basename(path) if rel.startswith("..") else rel).replace(os.sep, "_")
            d = os.path.join(o.out, "differ", name)
            os.makedirs(d, exist_ok=True)
            shutil.copy(path, d)
            for tag, (out, err, code) in (("a", a), ("b", b)):
                with open(os.path.join(d, tag + ".out"), "wb") as f:
                    f.write(out)
                with open(os.path.join(d, tag + ".err"), "wb") as f:
                    f.write(err)
                with open(os.path.join(d, tag + ".code"), "w") as f:
                    f.write(str(code))
            what = [k for k, x, y in (("stdout", a[0], b[0]), ("stderr", a[1], b[1]), ("exit", a[2], b[2])) if x != y]
            print(f"DIFFER {os.path.relpath(path, ROOT)}: {', '.join(what)}", flush=True)
    print(f"{len(files)} programs, {differ} differ" + (f" (details in {os.path.join(o.out, 'differ')})" if differ else ""))
    sys.exit(1 if differ else 0)


if __name__ == "__main__":
    main()
