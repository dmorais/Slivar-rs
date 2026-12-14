# Release notes

## Unreleased

- Docs: an X-linked pair through a hemizygous parent is reported whatever
  that parent's affected status; the caveat for a healthy father is in
  [differences-from-upstream.md](differences-from-upstream.md#genotypes-and-fields).

## 0.3.0 (2026-12-11)

- `compound-hets` and the shipped `comphet_side` read a hemizygous parent
  carrying the first ALT as transmitting one allele, so a daughter het from
  her hemizygous father at one site and from her mother at another is a
  compound heterozygote. A diploid `1/1` parent keeps upstream's rejection.
- `expr` reports once per run, on stderr, a pedigree female with a called
  haploid genotype on X.
- README: how to combine `sample.hemi` with the pedigree sex and the
  chromosome.

Tested: 152 tests, the 23 golden cases against upstream unchanged (every
`compound-hets` case among them), three independent reviews. On
`+fixploidy` input the output is byte-identical to 0.2.0; on sex-aware
input `compound-hets` and `comphet_side` can add X-linked pairs for a
daughter with a hemizygous father and never remove a call.

## 0.2.0 (2026-12-11)

- Sex-aware genotypes. A haploid call (`1` or `0` for a male on X or Y, or
  on MT) is read as the hemizygous call it is, and a haploid `.` as missing,
  on their own or next to diploid calls in the same record, so a VCF from a
  sex-aware caller (DRAGEN, GATK with per-sample ploidy) no longer needs
  `bcftools +fixploidy` before `expr`, `tsv` or `compound-hets`. A haploid
  `1` is `hom_alt` with `alts` 2; two new sample attributes, `hemi` and
  `ploidy`, tell a haploid call from a diploid one; `sample.GT` has one
  entry per allele of the call, without padding; and `variant.aaf` counts
  alleles by ploidy. Diploid calls are classified exactly as before, and
  `duo-del` and `ddc` read every call as before. Upstream reads a haploid
  call next to a diploid one as unknown; the details are in
  [differences-from-upstream.md](differences-from-upstream.md#genotypes-and-fields).

- `compound-hets` tests the sample tags before it copies the CSQ string, so
  records without a tag (almost all of them) cost no copy. On 20 WGS
  families from 1000 Genomes with VEP annotation it was 12% slower than
  upstream 0.3.1; on the same kind of input it is now about twice as fast
  as before. Output unchanged. Diagnosed by Julien Tremblay.
- The QuickJS engine's stack limit is 16 MiB (was 8 MiB): a 5,000-deep
  recursion failed on arm64 macOS debug builds, where frames are larger.
- `highest_impact_order` follows upstream 0.3.4's `default-order.txt`, which
  added `coding_transcript` and `sequence`; the numbers differ from 0.3.1's.
  See [differences-from-upstream.md](differences-from-upstream.md#expr).

Tested on 20 WGS DRAGEN trios from 1000 Genomes (Julien Tremblay): `expr`
and `compound-hets` output identical to 0.1.0 on the diploid input, and on
two families with the male X and Y calls rewritten as haploid (485,000
records), identical to the `+fixploidy -f 2` workflow, 21,248
`x_linked_recessive` tags among them. `tsv`, `ddc` and `duo-del` were not
run on real data for this release.

## 0.1.0 (2026-12-10)

First version. slivar-rs is a Rust port of upstream slivar 0.3.4, with
filter functions in Python as well as JavaScript.

### What it does

- All six upstream subcommands: `expr`, `make-gnotate`, `compound-hets`,
  `tsv`, `duo-del` and `ddc`.
  - `expr` evaluates `--info`, `--trio`, `--sample-expr`, `--group-expr` and
    `--family-expr`, loads function files with `--js` or `--py`, annotates
    from gnotate archives with `-g`, and supports `--region` and
    `--exclude`. It writes the INFO annotations and the summary table
    upstream writes.
  - `ddc` writes upstream's own HTML page.
- A new subcommand, `eval`, evaluates expressions without a VCF, to try a
  functions file out.
- JavaScript runs in a native engine, with QuickJS as a fallback for
  JavaScript the native engine does not handle (`--js-engine
  auto|native|quickjs`). See [javascript.md](javascript.md).
- Python functions and expressions (`--py`, `--expr-lang py`), translated
  into the native engine; no Python installation is needed. See
  [python.md](python.md).
- A static Linux binary (`scripts/build-static.sh`) for clusters, and a CI
  workflow for GitHub. See [development.md](development.md).

### Speed

On 497,000 synthetic records, slivar-rs runs `expr` 2.9 to 5.5 times faster
than upstream, `ddc` 23 times, `compound-hets` 1.4, `tsv` 2.2 and `duo-del`
2.0. Details and the method are in [benchmarks.md](benchmarks.md). Timings
on real cohorts are still to come.

### How it was checked

Against upstream slivar 0.3.4:

- **Golden cases:** 159 of 159 match (VCF or table output, summary table,
  exit code): 97 for `expr`, 21 for `compound-hets`, 11 for `tsv`, 17 for
  `duo-del`, 13 for `ddc`. Pair ids and record order of `compound-hets` are
  identical, including on a 2,340-variant trio file.
- **JavaScript probes:** 525 expressions, each run as an `--info` filter and
  as a `--sample-expr`. 489 behave identically in the native engine; the
  other 36 are listed with their kind in
  `tests/golden/js-probes-known-differences.txt`. Under QuickJS, 508 of the
  516 that upstream accepts give upstream's result; the other eight are in
  `tests/golden/js-probes-quickjs-known-differences.txt`.
- **Random inputs:** `duo-del` on 551 random pedigree and VCF sets (about
  4,200 calls), `ddc` on about 1,000.
- **gnotate:** archives written by `make-gnotate` have the same entries, byte
  for byte, as upstream's for six source data sets, apart from the two text
  entries that hold a version and a date. Upstream reads them and produces
  identical annotations.
- **Python:** 450 expressions give CPython 3.13's result apart from 70 that
  are refused or differ on purpose; 52 `expr` runs in Python select exactly
  the variants upstream selects with the equivalent JavaScript.

Each milestone was then reviewed by an independent agent that had not
written the code, and so were the fixes: twelve reviews in all, together
comparing more than a million expressions and runs with upstream and with
CPython. Every review found real bugs, all fixed or listed in
[differences-from-upstream.md](differences-from-upstream.md). The test suite
has 141 tests and passes on the static binary as well.

Before release, the functionality was also checked on real family data.

### Not done yet

- Benchmarks on real cohorts. The functionality was checked on real family
  data before release; timings so far come from synthetic files.
- A back end that compiles user functions to Rust. Profiling showed it could
  bring the function-heavy benchmark from 7 s to about 4 s, but users would
  need a Rust toolchain; it is deferred until real data shows it matters.
- A native `CSQs` built-in; `js/csq.js` runs through QuickJS meanwhile.

### Known limits

- The bundled htslib is 1.19.1; upstream's binary uses 1.22.1. See
  [differences-from-upstream.md](differences-from-upstream.md#htslib-version).
- Remote files (`http://`, `s3://`) are not supported.
- gnotate archives of gnomAD size have not been tested for memory and load
  time.
- Python: integers lose precision beyond 2**53, dictionaries with thousands
  of keys are slow, and nothing stops a loop that never ends. See
  [python.md](python.md#differences-from-cpython).
- QuickJS: memory is capped at 1 GiB by default
  (`SLIVAR_QUICKJS_MEMORY_MB`). See [javascript.md](javascript.md#quickjs).
