# slivar-rs

A Rust port of [slivar](https://github.com/brentp/slivar) (MIT, Brent Pedersen).
Goal: the `expr` subcommand first, with user functions written in JavaScript or
Python compiled to a shared expression tree and evaluated natively.

Status: milestone M1. `expr` accepts the upstream options, matches a pedigree to
the VCF, and passes variants through. Options that need the expression engine
exit with a "not implemented" error.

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

## Attribution

Test data under `tests/data/` and the files in `js/` come from upstream slivar.
See `LICENSE-upstream-slivar`.
