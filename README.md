# slivar-rs

A Rust port of [slivar](https://github.com/brentp/slivar) (MIT, Brent Pedersen).
Goal: the `expr` subcommand first, with user functions written in JavaScript or
Python compiled to a shared expression tree and evaluated natively.

Status: milestone M4. Four subcommands work:

- `expr` evaluates `--info`, `--trio`, `--sample-expr`, `--group-expr` and
  `--family-expr`, loads function files with `--js`, annotates from gnotate
  archives with `-g`, and supports `--region` and `--exclude`. It writes the
  INFO annotations and summary table upstream writes.
- `make-gnotate` builds gnotate archives from one or more VCFs.
- `compound-hets` pairs variants within a gene (from CSQ, BCSQ or ANN) and
  writes `slivar_comphet`, with `--sample-field`, `--skip` and
  `--allow-non-trios`.
- `tsv` turns a filtered VCF into a table, one row per variant, sample and
  inheritance mode.

Checked against upstream slivar 0.3.4:

- 123 of 123 golden cases match (VCF or table output, summary table, exit
  code): 93 for `expr`, 19 for `compound-hets`, 11 for `tsv`. Pair ids and
  record order of `compound-hets` are identical, including on a 2,340-variant
  trio file.
- 525 JavaScript probes, each run as an `--info` filter and as a
  `--sample-expr`: 489 behave identically both ways; the other 36 are listed
  with their kind in `tests/golden/js-probes-known-differences.txt`.
- Archives written by `make-gnotate` have the same entries, byte for byte, as
  upstream's for six source data sets (see `tests/gnotate.rs`), apart from
  the two text entries that hold a version and a date. Upstream reads them
  and produces identical annotations.

Not implemented yet: the subcommands `duo-del` and `ddc`.

## Expression language

Expressions and `--js` files are JavaScript, parsed with oxc and lowered to an
intermediate representation that a Rust interpreter evaluates. FORMAT and INFO
fields are decoded only when an expression reads them. Command-line
expressions run in strict mode and function files in sloppy mode, as upstream.

Supported: `var`, functions (declarations, expressions, arrows, closures,
recursion), `if`/`else`, `for`, `for...of`, `while`, `do...while`, `break`,
`continue`, `return`, `throw`, `new Error(...)`, arithmetic, comparison,
logical and bitwise operators, `in`, `typeof`, `void`, `delete obj.prop`, the
ternary, object and array literals, template literals, regular expression
literals, the common array, string, number and `Math` methods, `parseFloat`,
`parseInt`, `isNaN`, `isFinite`, `Array.isArray`, `Object.keys`.

Anything else the engine recognises as unsupported stops the run with an
error that names the feature, instead of turning into "no variant matched".
Two independent reviews probed this with several hundred expressions; a
feature neither they nor the tests thought of could still slip through.
Rejected when the expression is loaded: `let`/`const`, `new` (except `Error`),
`this`, classes, getters and setters, `try`/`catch`, `switch`, `for...in`, labels, spread,
destructuring, default parameters, optional chaining, `??`, generators, async,
and the globals `JSON`, `Date`, `eval`, `arguments`. Rejected when first
evaluated: methods the engine lacks (for example `padStart`, `flatMap`,
`Math.random`), assigning to `INFO`/`variant`/sample attributes, and the
`index` property of a `match` result. `js/csq.js` uses `new Proxy` and
therefore does not load; a native `CSQs` built-in is planned.

## Known differences from upstream

- Stale values. When a record has no AD field (or a mis-sized one), upstream
  still serves `sample.AB` from the previous record; when a record has no GT,
  it serves the previous record's `het`/`hom_ref`/`alts` and `variant.aaf`.
  slivar-rs raises "unknown attribute" for that sample and variant instead,
  which counts as an expression error (the run stops if more than 20% of
  variants error after the first 1,000).
- `tsv` without `-c`: upstream writes two empty cells after the INFO columns
  and one at the end of each row, so the values sit two columns to the right
  of their headers. slivar-rs writes rows that line up with the header.
- Pedigree files separated by spaces: upstream requires tabs and stops.
  slivar-rs accepts spaces when a line has no tab.
- Warning and error messages on stderr are similar but not identical.
- `SLIVAR_INFO_WHITELIST` and `SLIVAR_FORMAT_WHITELIST` are ignored: fields are
  decoded on demand, so there is nothing to restrict.
- Regular expressions use the Rust `regex` syntax, which has no look-around
  or back-references.
- slivar-rs accepts some syntax upstream's engine rejects: arrow functions,
  `for...of`, template literals, `Array.includes`/`find`/`findIndex`.
- `make-gnotate` with `sum`: upstream adds the first long allele (REF plus ALT
  over 13 bases) of each chromosome to itself, doubling its value. slivar-rs
  does not.
- `make-gnotate -m`: upstream discards the message and stores only the date.
  slivar-rs stores both. It also leaves no temporary files next to the
  archive, and writes no archive at all when the run fails.
- `make-gnotate` and positions above 268,435,456: the archive format holds 28
  bits of position. Upstream wraps larger positions onto small ones, which
  later annotates unrelated sites. slivar-rs stops with an error.
- `make-gnotate` stops with an error where upstream writes duplicate zip
  entries: two fields with the same destination name, two contigs that
  normalise to the same name (`chrM` and `MT`), or a chromosome that appears
  twice in an unsorted first VCF.
- `expr -g` stops with an error when the VCF already declares one of the
  archive's fields with another type. Upstream also fails, later.
- Truncated or corrupt input read with `--region`: upstream stops at the
  damage and exits 0 with part of the variants. slivar-rs exits with an error.
- `--exclude`: upstream stops reading the BED at the first blank line;
  slivar-rs reads all of it. A line whose start is after its end is an error.
- With a sample id listed under two families, the family id reported for a
  `--family-expr` match can differ, because upstream's family order comes
  from a hash table.
- htslib version. slivar-rs builds htslib 1.19.1; the upstream binary uses
  1.22.1. The one behaviour change found so far that affects results, record
  length from `SVLEN` (it drives `variant.stop` and `--exclude`), is
  reimplemented and tested. A record with a duplicated FORMAT key (`GT:GT`)
  is written differently, and other differences may exist. Region queries
  still use the bundled version's notion of where a structural variant ends.

## Build and test

    cargo build --release
    cargo test
    cargo clippy --all-targets -- -D warnings

Requires a C compiler and zlib (htslib is compiled from source by `rust-htslib`).

## Golden tests

`tests/golden/cases.txt` lists `expr` invocations. `tests/golden/expected/` holds
the outputs of upstream slivar 0.3.4 (release binary, sha256
`db311a0c041014b9df434855fdbf9984e8a02e3b1f3a38937b7690f3b14e5039`) for each case.
`tests/golden/implemented.txt` names the cases slivar-rs must reproduce exactly;
all others must fail loudly. Regenerate with:

    scripts/make-golden.sh /path/to/upstream/slivar
    gzip -n -9 tests/golden/expected/*.vcf
    scripts/make-js-probes.sh /path/to/upstream/slivar > tests/golden/js-probes.expected

Cases named `rv_*` and the JavaScript probes come from an independent review
of the code; their inputs are in `tests/data/review/`.

## Attribution

Test data under `tests/data/` and the files in `js/` come from upstream slivar.
See `LICENSE-upstream-slivar`.
