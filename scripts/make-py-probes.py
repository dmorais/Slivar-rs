#!/usr/bin/env python3
"""Evaluate the Python probes with CPython and print one canonical line per
probe, in the form `slivar-rs eval` prints its own results.

usage: scripts/make-py-probes.py tests/python/functions.py tests/python/probes.txt > tests/python/probes.expected

slivar-rs keeps numbers as 64-bit floats and tuples as lists, so the
canonical form prints a whole float as an integer and a tuple as a list.
"""
import math
import sys


def canon(v):
    if v is None or isinstance(v, bool):
        return repr(v)
    if isinstance(v, int):
        return repr(v) if abs(v) < 10**16 else repr(float(v))
    if isinstance(v, float):
        if v == v and abs(v) != math.inf and v == int(v) and abs(v) < 1e16:
            return repr(int(v))
        return repr(v)
    if isinstance(v, str):
        return repr(v)
    if isinstance(v, (list, tuple)):
        return "[" + ", ".join(canon(x) for x in v) + "]"
    if isinstance(v, dict):
        return "{" + ", ".join(f"{canon(k)}: {canon(x)}" for k, x in v.items()) + "}"
    if isinstance(v, (range, zip, enumerate, reversed)) or type(v).__name__ in ("list_reverseiterator", "reversed", "dict_keys", "dict_values", "dict_items"):
        return canon(list(v))
    if callable(v):
        return "<function>"
    raise TypeError(f"no canonical form for {type(v).__name__}")


def main():
    functions, probes = sys.argv[1], sys.argv[2]
    env = {"__name__": "probes"}
    exec(compile(open(functions).read(), functions, "exec"), env)
    for line in open(probes):
        line = line.rstrip("\n")
        if not line.strip() or line.startswith("#"):
            continue
        try:
            print(canon(eval(line.strip(), dict(env))))
        except Exception as e:  # the probe is expected to fail the same way
            print(f"ERROR: {type(e).__name__}")


main()
