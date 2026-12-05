"""Functions used by the Python probes. Everything here must be valid for
both CPython and slivar-rs."""
import math

MIN_GQ = 20
NAMES = ["HG002", "HG003", "HG004"]
LIMITS = {"gq": 20, "dp": 10, "ab_low": 0.2, "ab_high": 0.8}


def fib(n):
    if n < 2:
        return n
    return fib(n - 1) + fib(n - 2)


def fact(n):
    result = 1
    for i in range(2, n + 1):
        result *= i
    return result


def stats(xs, scale=1):
    total = 0
    for x in xs:
        total += x * scale
    return {"n": len(xs), "sum": total, "mean": total / len(xs) if xs else None}


def classify(af: float) -> str:
    if af is None:
        return "missing"
    elif af < 0.01:
        return "rare"
    elif 0.01 <= af < 0.05:
        return "low"
    else:
        return "common"


def pairs(xs):
    out = []
    for i, x in enumerate(xs):
        for j in range(i + 1, len(xs)):
            out.append((x, xs[j]))
    return out


def counter(words):
    d = {}
    for w in words:
        d[w] = d.get(w, 0) + 1
    return d


def first_over(xs, limit):
    for x in xs:
        if x > limit:
            return x
    return None


def collatz(n):
    steps = 0
    while n != 1:
        if n % 2 == 0:
            n = n // 2
        else:
            n = 3 * n + 1
        steps += 1
    return steps


def skip_and_stop(xs):
    out = []
    for x in xs:
        if x < 0:
            continue
        if x > 100:
            break
        out.append(x)
    return out


def make_adder(n):
    def add(x):
        return x + n
    return add


def make_scaler(k):
    return lambda x: x * k


def apply_twice(f, x):
    return f(f(x))


def swap(a, b):
    a, b = b, a
    return [a, b]


def unpack3(t):
    a, (b, c) = t
    return a + b + c


def no_return(x):
    y = x + 1


def bare_return(x):
    if x:
        return
    return 1


def defaults(a, b=2, c="x", d=None, e=-1.5, f=True):
    return [a, b, c, d, e, f]


def check_positive(x):
    if x <= 0:
        raise ValueError("must be positive")
    return x


def checked(x):
    assert x > 0, "x must be positive"
    return math.sqrt(x)


def mutate(xs):
    xs.append(99)
    xs[0] = -1
    return len(xs)


def build(n):
    table = {}
    for i in range(n):
        key = f"k{i}"
        table[key] = i * i
    table["k0"] += 5
    return table


def nested_lists(n):
    grid = [[i * j for j in range(n)] for i in range(n)]
    grid[1][1] += 10
    return grid


def shadow(len_):
    total = 0
    for total in range(len_):
        pass
    return total


def local_before_global():
    limit = MIN_GQ * 2
    return limit


def uses_names():
    return [n.lower() for n in NAMES if n.endswith("2") or n.endswith("4")]


def aug_ops(x):
    x += 3
    x -= 1
    x *= 4
    x /= 2
    x //= 3
    x %= 5
    x **= 2
    return x


def string_build(parts):
    s = ""
    for p in parts:
        s += p.upper() + "-"
    return s.rstrip("-")


def list_extend(xs, ys):
    zs = xs
    zs += ys
    return [len(xs), len(zs)]


def recursion_sum(xs):
    if not xs:
        return 0
    return xs[0] + recursion_sum(xs[1:])


def chained(a, b, c):
    x = y = a + b
    return x == y and y < c


def gq_ok(gq, dp, ab):
    return gq >= LIMITS["gq"] and dp >= LIMITS["dp"] and LIMITS["ab_low"] <= ab <= LIMITS["ab_high"]


def median(xs):
    s = sorted(xs)
    n = len(s)
    if n == 0:
        return None
    mid = n // 2
    return s[mid] if n % 2 else (s[mid - 1] + s[mid]) / 2


def closure_counter():
    items = []

    def push(x):
        items.append(x)
        return len(items)

    push(1)
    push(2)
    return push(3)


def loop_else_free(xs):
    found = False
    i = 0
    while i < len(xs) and not found:
        found = xs[i] == 3
        i += 1
    return [found, i]


def tick(log, value):
    """Record an evaluation, for probes that check what is evaluated and how often."""
    log.append(value)
    return value


def comp_outer(xs):
    return [xs for xs in [xs, xs]]


def comp_same(x):
    return [x * 2 for x in x]


def comp_split(s):
    return [s.upper() for s in s.split(",")]


def comp_range(n):
    return [n for n in range(n) if n % 2]


def gen_same(xs):
    return [sum(xs for xs in xs), any(xs > 1 for xs in xs), all(xs > 0 for xs in xs)]


def cyclic():
    x = [1]
    x.append(x)
    return x


def cyclic_dict():
    d = {"a": 1}
    d["self"] = d
    return d


def in_place(n):
    a = b = [1]
    a *= n
    c = d = [1]
    c += [2]
    e = f = "s"
    e *= 2
    return [a, b, c, d, e, f]


def too_deep(n):
    return too_deep(n + 1)


def deep(n):
    x = []
    for i in range(n):
        x = [x]
    return x


def deep_dict(n):
    d = {}
    for i in range(n):
        d = {"k": d}
    return d


def shadows(x):
    id = x
    type = "snp"
    filter = [id, type]
    len = 3
    return [filter, len]


def shadow_param(len, max):
    return len + max


def loop_shadow():
    out = []
    for id in range(3):
        out.append(id)
    return [out, [type for type in "ab"]]
