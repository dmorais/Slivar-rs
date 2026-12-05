#!/usr/bin/env python3
"""Time slivar-rs against upstream slivar on one VCF and print a table.

usage: scripts/bench.py --upstream /path/to/slivar --slivar-rs target/release/slivar-rs \\
           --vcf big.vcf --ped trio.ped [--repeat 3] [--gnotate archive.zip]

Each case runs --repeat times; the fastest wall time and the largest peak
memory are reported. Output goes to /dev/null, so the numbers include
reading, evaluating and formatting, but not disk writes. The outputs of the
two programs are compared once per expr case (records only) unless
--no-check. The other subcommands run on inputs derived from the same VCF
with slivar-rs (variants selected by denovo, recessive and comphet_side).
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
    """Run once; return (seconds, peak resident MiB, exit code).

    Peak memory is the high-water mark from /proc, polled while the program
    runs (the kernel's own figure for a child includes the Python process
    it was forked from). It is 0 where /proc is not available.
    """
    start = time.perf_counter()
    p = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
    peak = 0
    while p.poll() is None:
        try:
            with open(f"/proc/{p.pid}/status") as fh:
                for line in fh:
                    if line.startswith("VmHWM:"):
                        peak = max(peak, int(line.split()[1]))
        except OSError:
            pass
        time.sleep(0.01)
    return time.perf_counter() - start, peak / 1024, p.returncode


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
    ap.add_argument("--csq", default="BCSQ", help="INFO field with consequences, for tsv")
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

        # The other subcommands, on inputs derived from the same VCF.
        filtered, paired = f"{tmp}/filtered.vcf", f"{tmp}/comphet.vcf"
        select = [x for f in ("denovo", "recessive", "comphet_side") for x in ("--trio", f"{f}:{f}(kid, mom, dad)")]
        subprocess.run([a.rs, "expr", "--pass-only", "--js", a.js] + base + select + ["-o", filtered], stderr=subprocess.DEVNULL)
        subprocess.run([a.rs, "compound-hets", "-v", filtered, "-p", a.ped, "-s", "comphet_side", "-s", "denovo", "-o", paired], stderr=subprocess.DEVNULL)
        others = [
            ("compound-hets", ["compound-hets", "-v", filtered, "-p", a.ped, "-s", "comphet_side", "-s", "denovo", "-o", "/dev/null"]),
            ("tsv", ["tsv", "-s", "slivar_comphet", "-s", "denovo", "-s", "recessive", "-c", a.csq, "-p", a.ped, "-o", "/dev/null", paired]),
            ("duo-del", ["duo-del", "-p", a.ped, "-s", "1", "-S", "1", a.vcf]),
            ("ddc", ["ddc", "--chrom", "*", "--info-fields", "DP,QUAL", "--fmt-fields", "GQ,AB,DP", "--html", f"{tmp}/ddc.html", a.vcf, a.ped]),
            ("make-gnotate", ["make-gnotate", "--prefix", f"{tmp}/gno", "-f", "AF:bench_af", a.vcf]),
        ]
        for name, args in others:
            up = best([a.upstream] + args, a.repeat)
            rs = best([a.rs] + args, a.repeat)
            rows.append((name, up, rs, None, ""))
            print(f"done: {name}", file=sys.stderr)

    def cell(r):
        return "" if r is None else f"{r[0]:.2f} s, {r[1]:.0f} MiB" + ("" if r[2] == {0} else f" (exit {sorted(r[2])})")

    print("| case | upstream | slivar-rs JavaScript | slivar-rs Python | speed-up (JS) | same records |")
    print("|---|---|---|---|---|---|")
    for name, up, rs, rp, same in rows:
        print(f"| {name} | {cell(up)} | {cell(rs)} | {cell(rp)} | {up[0] / rs[0]:.1f}x | {same} |")


main()
