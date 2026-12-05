#!/usr/bin/env python3
"""Time slivar-rs against upstream slivar on one VCF and print a table.

usage: scripts/bench.py --upstream /path/to/slivar --slivar-rs target/release/slivar-rs \\
           --vcf big.vcf --ped trio.ped [--repeat 3] [--gnotate archive.zip]

Each case runs --repeat times; the fastest wall time and the largest peak
memory are reported. Output goes to /dev/null, so the numbers include
reading, evaluating and formatting, but not disk writes. The outputs of the
two programs are compared once per case (records only) unless --no-check.
"""
import argparse
import hashlib
import os
import subprocess
import sys
import tempfile
import time

TRIO_INLINE = ("kid.het && mom.hom_ref && dad.hom_ref && kid.GQ > 20 && mom.GQ > 20 && dad.GQ > 20 && kid.DP > 10",
               "kid.het and mom.hom_ref and dad.hom_ref and kid.GQ > 20 and mom.GQ > 20 and dad.GQ > 20 and kid.DP > 10")
INFO = ("variant.FILTER == 'PASS' && INFO.DP > 100 && INFO.AF[0] < 0.5",
        "variant.FILTER == 'PASS' and INFO.DP > 100 and INFO.AF[0] < 0.5")
SAMPLE = ("sample.het && sample.GQ >= 20 && sample.AB > 0.2 && sample.AB < 0.8",
          "sample.het and sample.GQ >= 20 and 0.2 < sample.AB < 0.8")
TRIO_FUNCS = ["denovo", "x_denovo", "recessive", "x_recessive", "uniparent_disomy", "comphet_side", "fake_auto_dom"]
FAMILY_FUNCS = ["segregating_dominant", "segregating_recessive", "segregating_denovo"]


def run(cmd, env=None):
    """Run once; return (seconds, peak resident MiB, exit code)."""
    start = time.perf_counter()
    p = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
    _, status, usage = os.wait4(p.pid, 0)
    p.returncode = os.waitstatus_to_exitcode(status)
    return time.perf_counter() - start, usage.ru_maxrss / 1024, p.returncode


def best(cmd, repeat):
    runs = [run(cmd) for _ in range(repeat)]
    codes = {r[2] for r in runs}
    return min(r[0] for r in runs), max(r[1] for r in runs), codes


def digest(cmd, out):
    """Hash of the records an expr-like command writes to `out`."""
    subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    h = hashlib.md5()
    try:
        with open(out, "rb") as fh:
            for line in fh:
                if not line.startswith(b"##"):
                    h.update(line)
    except FileNotFoundError:
        return None
    return h.hexdigest()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--upstream", required=True)
    ap.add_argument("--slivar-rs", required=True, dest="rs")
    ap.add_argument("--vcf", required=True)
    ap.add_argument("--ped", required=True)
    ap.add_argument("--js", default="js/slivar-functions.js")
    ap.add_argument("--py", default="py/slivar-functions.py")
    ap.add_argument("--gnotate")
    ap.add_argument("--repeat", type=int, default=3)
    ap.add_argument("--no-check", action="store_true")
    a = ap.parse_args()

    base = ["-v", a.vcf, "--ped", a.ped]
    trio_fn = [x for f in TRIO_FUNCS for x in ("--trio", f"{f}:{f}(kid, mom, dad)")]
    fam_js = [x for f in FAMILY_FUNCS for x in ("--family-expr", f"{f}:fam.every({f})")]
    fam_py = [x for f in FAMILY_FUNCS for x in ("--family-expr", f"{f}:all({f}(s) for s in fam)")]
    # name, javascript arguments, python arguments (None: no Python variant)
    cases = [
        ("no expression (read and write)", base, None),
        ("--info filter", base + ["--info", INFO[0]], base + ["--expr-lang", "py", "--info", INFO[1]]),
        ("one --trio expression", base + ["--trio", "dn:" + TRIO_INLINE[0]], base + ["--expr-lang", "py", "--trio", "dn:" + TRIO_INLINE[1]]),
        ("--sample-expr", base + ["--sample-expr", "hq:" + SAMPLE[0]], base + ["--expr-lang", "py", "--sample-expr", "hq:" + SAMPLE[1]]),
        ("7 trio functions from a file", base + ["--js", a.js] + trio_fn, base + ["--py", a.py] + trio_fn),
        ("3 family functions from a file", base + ["--js", a.js] + fam_js, base + ["--py", a.py] + fam_py),
        ("--info and 7 trio functions, --pass-only", base + ["--pass-only", "--js", a.js, "--info", INFO[0]] + trio_fn,
         base + ["--pass-only", "--py", a.py, "--info", INFO[1]] + trio_fn),
    ]
    if a.gnotate:
        cases.append(("gnotate annotation", base + ["-g", a.gnotate], None))

    rows = []
    with tempfile.TemporaryDirectory() as tmp:
        for name, js, py in cases:
            up = best([a.upstream, "expr"] + js + ["-o", "/dev/null"], a.repeat)
            rs = best([a.rs, "expr"] + js + ["-o", "/dev/null"], a.repeat)
            rp = best([a.rs, "expr"] + py + ["-o", "/dev/null"], a.repeat) if py else None
            same = ""
            if not a.no_check:
                outs = [digest([a.upstream, "expr"] + js + ["-o", f"{tmp}/u.vcf"], f"{tmp}/u.vcf"),
                        digest([a.rs, "expr"] + js + ["-o", f"{tmp}/r.vcf"], f"{tmp}/r.vcf")]
                if py:
                    outs.append(digest([a.rs, "expr"] + py + ["-o", f"{tmp}/p.vcf"], f"{tmp}/p.vcf"))
                same = "yes" if len(set(outs)) == 1 and outs[0] else "NO"
            rows.append((name, up, rs, rp, same))
            print(f"done: {name}", file=sys.stderr)

    def cell(r):
        return "" if r is None else f"{r[0]:.2f} s, {r[1]:.0f} MiB" + ("" if r[2] == {0} else f" (exit {sorted(r[2])})")

    print("| case | upstream | slivar-rs JavaScript | slivar-rs Python | speed-up (JS) | same records |")
    print("|---|---|---|---|---|---|")
    for name, up, rs, rp, same in rows:
        print(f"| {name} | {cell(up)} | {cell(rs)} | {cell(rp)} | {up[0] / rs[0]:.1f}x | {same} |")


main()
