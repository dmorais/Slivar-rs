# Building, testing and releasing

## Build and test

    cargo build --release
    cargo test
    cargo clippy --all-targets -- -D warnings

Building needs Rust, a C compiler and libclang (`libclang-dev` on Debian and
Ubuntu, `clang-devel` on RHEL and Rocky; the Xcode command-line tools on
macOS): `rust-htslib` compiles htslib and zlib from source and generates its
bindings with bindgen. The binary is `target/release/slivar-rs`.

## Static Linux binary

    scripts/build-static.sh --test

builds a binary with no shared libraries, runs the whole test suite on it
and copies that same file to `dist/` with its SHA-256. It runs on any Linux
of the same architecture with kernel 3.2 or newer, which covers the usual
cluster images. Besides the above, it needs the static C library
(`libc6-dev` on Debian and Ubuntu, `glibc-static` on RHEL and Rocky).

## Continuous integration

`.github/workflows/ci.yml` runs on GitHub:

- lint and tests on pushes to `main` and on pull requests;
- then the static build for x86-64 and arm64, with the tests run against the
  binary;
- for a tag equal to `v` plus the version in `Cargo.toml`, also a build and
  test on macOS (arm64), and a draft release with the three binaries, which
  stays private until published by hand. Any other tag starting with `v`
  fails right after checkout.

CI uses a fixed Rust version, `RUST_VERSION` at the top of the workflow, so
that a new Rust release cannot break it by adding lints. To move to a newer
version, run `cargo clippy --all-targets -- -D warnings` with it, fix what it
reports, then raise `RUST_VERSION`.

The macOS job runs for tags and manual starts only, because macOS minutes are
billed at ten times the Linux rate on a private repository.

## Golden tests

`tests/golden/cases.txt` lists command lines; the prefix of each case name
picks the subcommand (`ch_` for `compound-hets`, `tsv_`, `dd_` for
`duo-del`, `ddc_`, anything else `expr`). `tests/golden/expected/` holds the
outputs of upstream slivar 0.3.4 (release binary, sha256
`db311a0c041014b9df434855fdbf9984e8a02e3b1f3a38937b7690f3b14e5039`) for each
case. `tests/golden/implemented.txt` names the cases slivar-rs must reproduce
exactly; all others must fail loudly. Regenerate with:

    scripts/make-golden.sh /path/to/upstream/slivar
    gzip -n -9 tests/golden/expected/*.vcf
    scripts/make-js-probes.sh /path/to/upstream/slivar > tests/golden/js-probes.expected

Cases named `rv_*` and the JavaScript probes come from independent reviews of
the code; their inputs are in `tests/data/review/`. The Python probes are
generated with `scripts/make-py-probes.py`, which needs CPython 3.13.

## Benchmarks

`scripts/bench.py` times upstream and slivar-rs on the same input; see
[benchmarks.md](benchmarks.md).
