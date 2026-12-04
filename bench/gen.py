"""Random V2 programs for bench/diff.py, written from DOCS 3 (the host language): functions that
compiled code takes (no closures made) and ones it doesn't, every kind of loop and scope, early
exits, try/catch/finally, errors caught and uncaught, uses before a `let`, and values whose
release order shows. Each program is deterministic and stops quickly.

    python3 bench/gen.py SEED          # print one program
    python3 bench/gen.py SEED --py     # one whose values include Python objects that log their
                                       # release (__del__), printed after each top-level statement
"""
import random
import sys

INT_OPS = ["+", "-", "*", "%"]
CMP_OPS = ["<", "<=", ">", ">=", "==", "!="]


class Gen:
    def __init__(self, seed, py=False):
        self.r = random.Random(seed)
        self.py = py
        self.funcs = []  # (name, nparams, defaults)
        self.depth = 0
        self.counter = 0
        # Loop counters: read in their loop's body, never assigned there (the loop must end).
        self.fixed = set()

    def name(self, prefix):
        self.counter += 1
        return f"{prefix}{self.counter}"

    def chance(self, p):
        return self.r.random() < p

    # -- expressions ----------------------------------------------------------------------------

    def int_expr(self, ints, d=0):
        r = self.r
        if d > 2 or not ints or r.random() < 0.3:
            if ints and r.random() < 0.6:
                return r.choice(ints)
            return str(r.choice([0, 1, 2, 3, 5, 7, 10, -1, -4, 100, 9223372036854775807]))
        k = r.random()
        if k < 0.55:
            op = r.choice(INT_OPS)
            right = self.int_expr(ints, d + 1)
            if op == "%" and r.random() < 0.8:
                right = str(r.choice([2, 3, 7, 10]))
            return f"({self.int_expr(ints, d + 1)} {op} {right})"
        if k < 0.65:
            return f"-{self.int_expr(ints, d + 1)}"
        if k < 0.75 and self.funcs:
            return self.call(ints, d)
        if k < 0.82:
            return f"({self.bool_expr(ints, d + 1)} ? {self.int_expr(ints, d + 1)} : {self.int_expr(ints, d + 1)})"
        if k < 0.9:
            return f"len({self.r.choice(['[1, 2, 3]', 'str(' + self.int_expr(ints, d + 1) + ')', '\"abc\"'])})"
        return f"div({self.int_expr(ints, d + 1)}, {r.choice(['2', '3', '-5', self.int_expr(ints, d + 1)])})"

    def bool_expr(self, ints, d=0):
        r = self.r
        k = r.random()
        if k < 0.6 or d > 2:
            return f"{self.int_expr(ints, d + 1)} {r.choice(CMP_OPS)} {self.int_expr(ints, d + 1)}"
        if k < 0.75:
            return f"({self.bool_expr(ints, d + 1)} && {self.bool_expr(ints, d + 1)})"
        if k < 0.9:
            return f"({self.bool_expr(ints, d + 1)} || {self.bool_expr(ints, d + 1)})"
        return f"!({self.bool_expr(ints, d + 1)})"

    def any_expr(self, ints, d=0):
        r = self.r
        k = r.random()
        if k < 0.45:
            return self.int_expr(ints, d)
        if k < 0.55:
            return self.bool_expr(ints, d)
        if k < 0.65:
            return f'f"v=${{{self.int_expr(ints, d + 1)}}}"'
        if k < 0.72:
            return f"[{self.int_expr(ints, d + 1)}, {self.int_expr(ints, d + 1)}]"
        if k < 0.78:
            return f"{{a: {self.int_expr(ints, d + 1)}, b: \"x\"}}"
        if k < 0.83:
            return f"{self.int_expr(ints, d + 1)} / {r.choice(['2', '4', '0', '3'])}"
        if k < 0.88:
            return f"str({self.int_expr(ints, d + 1)}) + \"!\""
        if k < 0.92:
            if self.py and r.random() < 0.6:
                return f'make("h{self.name("")}")'
            return "null"
        if k < 0.96:
            return f"({r.choice(['null', '1', 'x0' if 'x0' in ints else '2'])} ?? {self.int_expr(ints, d + 1)})"
        return r.choice(['"text"', "1.5", "true", "[]", "{}"])

    def call(self, ints, d):
        name, n, defaults = self.r.choice(self.funcs)
        args = [self.int_expr(ints, d + 1) for _ in range(n - (self.r.randrange(defaults + 1) if defaults else 0))]
        # The first parameter of every generated function is a recursion budget: keep it small.
        if args:
            args[0] = str(self.r.choice([0, 1, 1, 2]))
        if defaults and self.chance(0.2):
            args.append(f"d{n - 1}: {self.int_expr(ints, d + 1)}")
        return f"{name}({', '.join(args)})"

    # -- statements -----------------------------------------------------------------------------

    def block(self, ints, indent, budget, in_loop=False, in_func=True):
        lines = []
        ints = list(ints)
        for _ in range(self.r.randint(1, max(1, budget))):
            lines += self.stmt(ints, indent, budget - 1, in_loop, in_func)
        return lines

    def stmt(self, ints, indent, budget, in_loop, in_func):
        r = self.r
        pad = "    " * indent
        k = r.random()
        if budget <= 0 or k < 0.25:
            v = self.name("x")
            line = f"{pad}let {v} = {self.int_expr(ints)}"
            ints.append(v)
            return [line]
        free = [v for v in ints if v not in self.fixed]
        if k < 0.35 and free:
            v = r.choice(free)
            if r.random() < 0.5:
                return [f"{pad}{v} = {self.int_expr(ints)}"]
            return [f"{pad}{v} {r.choice(['+=', '-=', '*='])} {self.int_expr(ints)}"]
        if k < 0.42:
            return [f"{pad}print({self.any_expr(ints)}, {self.any_expr(ints)})"]
        if k < 0.52:
            out = [f"{pad}if {self.bool_expr(ints)} {{"] + self.block(ints, indent + 1, budget - 1, in_loop, in_func)
            if r.random() < 0.4:
                out += [f"{pad}}} elif {self.bool_expr(ints)} {{"] + self.block(ints, indent + 1, budget - 1, in_loop, in_func)
            if r.random() < 0.5:
                out += [f"{pad}}} else {{"] + self.block(ints, indent + 1, budget - 1, in_loop, in_func)
            return out + [f"{pad}}}"]
        if k < 0.62:
            v = self.name("i")
            it = r.choice([f"0..{r.randint(0, 6)}", f"range({r.randint(0, 5)})", "[3, 1, 2]", '"ab"', "{p: 1, q: 2}", f"{r.randint(1, 4)}..{r.randint(0, 6)}"])
            two = it.startswith("{") and r.random() < 0.5
            head = f"{v}, {self.name('w')}" if two else v
            body = self.block(ints + ([v] if ".." in it or "range" in it else []), indent + 1, budget - 1, True, in_func)
            return [f"{pad}for {head} in {it} {{"] + body + [f"{pad}}}"]
        if k < 0.68:
            c = self.name("c")
            self.fixed.add(c)
            body = self.block(ints + [c], indent + 1, budget - 1, True, in_func)
            return [f"{pad}let {c} = 0", f"{pad}while {c} < {r.randint(0, 5)} {{", f"{pad}    {c} += 1"] + body + [f"{pad}}}"]
        if k < 0.72 and in_loop:
            return [f"{pad}if {self.bool_expr(ints)} {{", f"{pad}    {r.choice(['break', 'continue'])}", f"{pad}}}"]
        if k < 0.78:
            out = [f"{pad}try {{"] + self.block(ints, indent + 1, budget - 1, in_loop, in_func)
            caught = r.random() < 0.8
            if caught:
                e = self.name("e")
                out += [f"{pad}}} catch ({e}) {{", f"{pad}    print({e}.type, {e}.message, {e}.line)"] + self.block(ints, indent + 1, budget - 2, in_loop, in_func)
            if r.random() < 0.4 or not caught:
                out += [f"{pad}}} finally {{", f'{pad}    print("finally")']
            return out + [f"{pad}}}"]
        if k < 0.82:
            return [f"{pad}if {self.bool_expr(ints)} {{", f'{pad}    throw error("ValueError", f"bad ${{{self.int_expr(ints)}}}")', f"{pad}}}"]
        if k < 0.86 and in_func:
            return [f"{pad}if {self.bool_expr(ints)} {{", f"{pad}    return {self.any_expr(ints)}", f"{pad}}}"]
        if k < 0.9:
            # A use before its let: the outer name, or a NameError (5.6).
            v = self.name("late")
            return [f"{pad}print({v} ?? 0)", f"{pad}let {v} = {self.int_expr(ints)}"] if self.chance(0.3) else [f"{pad}let {v} = [{self.int_expr(ints)}]", f"{pad}{v}.push({self.int_expr(ints)})", f"{pad}print({v}, len({v}), {v}[{r.choice(['0', '1', '0', '1', '5', '-1'])}])"]
        if k < 0.94:
            s = self.name("s")
            return [f'{pad}let {s} = ""', f"{pad}for {self.name('k')} in 0..{r.randint(0, 4)} {{", f'{pad}    {s} += "ab"', f"{pad}}}", f"{pad}print({s}, len({s}))"]
        if k < 0.97:
            d = self.name("m")
            return [f"{pad}let {d} = {{}}", f'{pad}{d}["k"] = {self.int_expr(ints)}', f'{pad}print({d}.get("k", 0), {d}.get("z", -1), {d}["k"])']
        return [f"{pad}print({self.call(ints, 0) if self.funcs else self.int_expr(ints)})"]

    # -- functions and the program --------------------------------------------------------------

    def function(self):
        name = self.name("f")
        n = self.r.randint(1, 4)
        defaults = self.r.randint(0, min(2, n - 1))
        params = ["n"] + [f"p{i}" for i in range(1, n - defaults)] + [f"d{i} = {self.r.randint(-3, 9)}" for i in range(n - defaults, n)]
        ints = ["n"] + [p.split(" ")[0] for p in params[1:]]
        lines = [f"func {name}({', '.join(params)}) {{"]
        # A bounded recursion on the budget n.
        if self.funcs or self.chance(0.6):
            lines += [f"    if n > 0 {{", f"        let r = {name}(n - 1{', ' if n > 1 else ''}{', '.join(ints[1:n - defaults])})"]
            lines[-1] = lines[-1].replace(", )", ")")
            lines += ["        print(r)", "    }"]
        # The body calls only functions defined before this one, so every call chain ends.
        lines += self.block(ints, 1, 4, False, True)
        if self.chance(0.4):
            # Makes closures: framed code, or the walker's for one made in a nested scope (5.12).
            lines += self.closures(ints)
        lines += [f"    return {self.any_expr(ints)}", "}"]
        self.funcs.append((name, n, defaults))
        return lines

    def closures(self, ints):
        """Closures made in a function's own scope, which keeps what they use (5.6)."""
        r = self.r
        k = r.random()
        g = self.name("g")
        if k < 0.15:
            return [f"    let {g} = func(y) => y + n", f"    print({g}(1))"]
        if k < 0.3:
            c = self.name("c")
            return [f"    let {c} = {self.int_expr(ints)}", f"    let {g} = func() {{", f"        {c} += {r.randint(1, 3)}", f"        return {c}", "    }", f"    print({g}(), {g}(), {c})"]
        if k < 0.45:
            # A func statement, hoisted to the top of the body.
            return [f"    func {g}(x) {{", f"        return x + n", "    }", f"    print({g}({self.int_expr(ints)}))"]
        if k < 0.6:
            return [f"    let {g} = [func() => {self.int_expr(ints)}, func(z) => z * n]", f"    print({g}[0](), {g}[1](3))"]
        if k < 0.75 or not self.py:
            t = self.name("t")
            return ["    if n >= 0 {", f"        let {t} = {self.int_expr(ints)}", f"        let {g} = func() => {t} + n", f"        print({g}())", "    }"]
        # A closure that outlives the call, keeping one object; the other goes when the call ends.
        o, u = self.name("o"), self.name("u")
        return [f'    let {o} = make("{o}")', f'    let {u} = make("{u}")', f"    let {g} = func() => {o}", f"    kept.push({g})", f"    print({g}(), {u})"]

    def program(self):
        out = PY_PRELUDE.splitlines() + ["let kept = []"] if self.py else []
        for _ in range(self.r.randint(2, 5)):
            out += self.function()
        ints = []
        for _ in range(self.r.randint(3, 8)):
            lines = self.stmt(ints, 0, 3, False, False)
            # Most top-level statements are caught, so one error doesn't end the program early.
            if self.chance(0.7) and not lines[0].startswith("let "):
                lines = ["try {"] + ["    " + l for l in lines] + ["} catch (e) {", "    print(e.type, e.message, e.line)", "}"]
            out += lines
            if self.py:
                out.append("print(take())")
                if self.chance(0.3):
                    out += ["kept = []", "print(take())"]
        for _ in range(self.r.randint(2, 6)):
            call = self.call(ints, 0)
            if self.chance(0.85):
                out += ["try {", f"    print({call})", "} catch (e) {", "    print(e.type, e.message, e.line, len(e.trace))", "}"]
            else:
                out += [f"print({call})"]
            if self.py:
                out.append("print(take())")
        return "\n".join(out) + "\n"


# Python objects whose release shows (INTERNALS 5.1): `make` gives one, `take` the names of
# those released since its last call.
PY_PRELUDE = """@py tr {
    log = []
    class Obj:
        def __init__(self, name):
            self.name = name
        def __del__(self):
            log.append(self.name)
        def __repr__(self):
            return "obj " + self.name
    def make(name):
        return Obj(name)
    def take():
        out = list(log)
        log.clear()
        return out
    @export { make, take }
}
@import { make, take } from tr"""


def program(seed, py=False):
    return Gen(seed, py).program()


if __name__ == "__main__":
    print(program(int(sys.argv[1]) if len(sys.argv) > 1 else 1, "--py" in sys.argv), end="")
