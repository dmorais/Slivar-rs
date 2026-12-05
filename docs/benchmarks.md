# Benchmarks

slivar-rs against upstream slivar 0.3.4, measured with `scripts/bench.py`.
The numbers below are indicative: the input is synthetic and the machine
small. Run the script on real data for figures that matter:

    scripts/bench.py --upstream /path/to/slivar --slivar-rs target/release/slivar-rs \
        --vcf cohort.vcf.gz --ped cohort.ped --gnotate gnomad.zip

## Run of 2026-12-05

- Input: the 9,940 variants of `tests/data/ashk-trio.vcf.gz` (one trio)
  repeated 50 times with shifted positions and distinct gene names: 497,000
  records, 217 MB of uncompressed VCF.
- Machine: 2 cores, 7 GB, Linux x86-64. Output discarded (`/dev/null`).
- Time: fastest of 3 runs. Peak memory: resident high-water mark of one run.
- Every `expr` case wrote the same records in all three columns.

| case | upstream | slivar-rs, JavaScript | slivar-rs, Python | speed-up |
|---|---|---|---|---|
| no expression (read and write) | 8.3 s, 4 MiB | 2.0 s, 8 MiB | | 4.1x |
| `--info` filter | 8.1 s, 5 MiB | 2.0 s, 8 MiB | 2.0 s, 9 MiB | 4.0x |
| one `--trio` expression | 11.6 s, 5 MiB | 2.1 s, 8 MiB | 2.1 s, 9 MiB | 5.5x |
| `--sample-expr` | 13.1 s, 5 MiB | 2.7 s, 8 MiB | 2.6 s, 10 MiB | 4.8x |
| 7 trio functions from a file | 20.2 s, 5 MiB | 7.0 s, 9 MiB | 7.4 s, 10 MiB | 2.9x |
| 3 family functions from a file | 18.7 s, 5 MiB | 6.2 s, 8 MiB | 7.4 s, 10 MiB | 3.0x |
| `--info` and 7 trio functions, `--pass-only` | 12.8 s, 5 MiB | 4.3 s, 9 MiB | 4.5 s, 10 MiB | 3.0x |
| gnotate annotation (small archive) | 8.7 s, 5 MiB | 2.1 s, 9 MiB | | 4.1x |
| `compound-hets` (117,000 records) | 0.71 s, 74 MiB | 0.51 s, 72 MiB | | 1.4x |
| `tsv` | 0.27 s, 3 MiB | 0.12 s, 7 MiB | | 2.2x |
| `duo-del` | 1.9 s, 127 MiB | 0.95 s, 59 MiB | | 2.0x |
| `ddc` | 24.6 s, 101 MiB | 1.1 s, 38 MiB | | 23x |

The speed-up column compares upstream with slivar-rs running JavaScript.

## The two JavaScript engines

Same input and machine, fastest of 3 runs.

| case | native engine | QuickJS |
|---|---|---|
| `--info` filter | 2.0 s | 2.5 s |
| one `--trio` expression | 2.1 to 2.3 s | 2.8 s |
| 7 trio functions from a file | 7.0 s | 12.5 s |

The native tree-walking interpreter is 1.8 times faster than QuickJS, a
bytecode interpreter, on the function-heavy case. Most of the difference is
the boundary: every field QuickJS reads crosses from JavaScript into Rust
through a proxy, while the native engine reads sample fields directly.

## Reading the numbers

- Reading and writing the VCF costs slivar-rs about 2.0 s here, and upstream
  about 8 s. For inline expressions that is nearly the whole run: evaluating
  one `--trio` expression on 497,000 records adds about 0.1 s.
- Functions loaded from a file are where the expression engine shows. The
  seven trio functions add 5 s to the 2 s of input and output: they call
  `hq` and `hq1` several times per variant, about 15 million calls in all,
  roughly 0.3 microseconds each. This is the part a faster back end could
  improve.
- Python costs the same as JavaScript for inline expressions and up to 20%
  more for functions from a file (argument-count checks and dictionary
  lookups such as `config["min_GQ"]`).
- Memory is flat for `expr`: records are streamed. `compound-hets` holds the
  records of one chromosome, `duo-del` one depth row per site.

## Where the time goes in the function-heavy case

Profile of the seven trio functions with the native engine (callgrind,
instruction counts, first 30,000 lines of the same file):

| part | share |
|---|---|
| expression interpreter (`Engine::run`) | 54% |
| of which reading sample and INFO fields from the record | about 5% |
| htslib parsing the VCF line | 14% |
| htslib formatting and writing the record | 7% |
| the rest of `evaluate` (per-trio bookkeeping, annotation) | about 25% |

Allocating and freeing memory is about 9% of the whole program, spread over
the interpreter and the per-variant bookkeeping.

The interpreter is the largest single part, but no one function inside it
dominates: the profile is flat. A back end that turned the functions into
compiled Rust would remove most of the 54%, bringing this case from 7 s to
perhaps 3.5 to 4 s. It would not change inline expressions, where the
interpreter is under 5% of the run.

## Not measured

- `make-gnotate`: the synthetic file has positions beyond the format's
  limit of 2^28. `scripts/bench.py` times it on real data.
- A gnotate archive of gnomAD size (memory and load time per chromosome).
- Compressed input and output, and more than one trio.
- Known slow spots of the Python engine, outside these cases: dictionaries
  are association lists (50,000 keys take about 3 s to fill), and building a
  string with `s += x` in a loop is quadratic.
