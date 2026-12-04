# slivar-rs

A Rust port of [slivar](https://github.com/brentp/slivar) (MIT, Brent Pedersen).
Goal: the `expr` subcommand first, with user functions written in JavaScript or
Python compiled to a shared expression tree and evaluated natively.

Status: milestone M2, after an independent review. `expr` evaluates `--info`,
`--trio`, `--sample-expr`, `--group-expr` and `--family-expr`, loads function
files with `--js`, supports `--region`, and writes the INFO annotations and
summary table upstream writes.

Checked against upstream slivar 0.3.4:

- 62 of 62 golden cases match (VCF output, summary table, exit code).
- 493 of 525 JavaScript probes behave identically; the other 32 are listed
  with a reason in `tests/golden/js-probes-known-differences.txt`.

Not implemented yet (the program exits with an error if you use them):
`--gnotate`, `--exclude`, and the other five subcommands.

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

Anything else stops the run with an error that names the feature. This is
deliberate: an unsupported feature never turns into "no variant matched".
Rejected when the expression is loaded: `let`/`const`, `new` (except `Error`),
`this`, classes, `try`/`catch`, `switch`, `for...in`, labels, spread,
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
- With several families, upstream lists the samples of a `--family-expr` INFO
  value in the order of its internal hash table. slivar-rs uses pedigree file
  order. The set of samples is the same.
- Warning and error messages on stderr are similar but not identical.
- `SLIVAR_INFO_WHITELIST` and `SLIVAR_FORMAT_WHITELIST` are ignored: fields are
  decoded on demand, so there is nothing to restrict.
- Regular expressions use the Rust `regex` syntax, which has no look-around
  or back-references.
- slivar-rs accepts some syntax upstream's engine rejects: arrow functions,
  `for...of`, template literals, `Array.includes`/`find`/`findIndex`.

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
