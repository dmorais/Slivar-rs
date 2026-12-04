# slivar-rs

A Rust port of [slivar](https://github.com/brentp/slivar) (MIT, Brent Pedersen).
Goal: the `expr` subcommand first, with user functions written in JavaScript or
Python compiled to a shared expression tree and evaluated natively.

Status: milestone M2. `expr` evaluates `--info`, `--trio`, `--sample-expr`,
`--group-expr` and `--family-expr`, loads function files with `--js`, supports
`--region`, and writes the INFO annotations and summary table upstream writes.
26 of 26 golden cases match upstream slivar 0.3.4.

Not implemented yet (the program exits with an error if you use them):
`--gnotate`, `--exclude`, and the other five subcommands.

## Expression language

Expressions and `--js` files are JavaScript, parsed with oxc and lowered to an
intermediate representation that a Rust interpreter evaluates. FORMAT and INFO
fields are decoded only when an expression reads them.

Supported: `var`/`let`/`const`, functions (declarations, expressions, arrows,
closures, recursion), `if`/`else`, `for`, `for...of`, `while`, `break`,
`continue`, `return`, `throw`, the usual operators including `in`, `typeof`
and the ternary, object and array literals, template literals, regular
expression literals, array methods (`every`, `some`, `filter`, `map`,
`forEach`, `find`, `reduce`, `indexOf`, `includes`, `join`, `slice`, `concat`,
`push`), string methods, `Math`, `parseFloat`, `parseInt`, `isNaN`.

Rejected at load time with the offending source text: `new`, `this`, classes,
`try`/`catch`, `switch`, spread, destructuring, default parameters, optional
chaining, `??`, generators, async. `js/csq.js` uses `new Proxy` and therefore
does not load; a native `CSQs` built-in is planned.

## Known differences from upstream

- With several families, upstream lists the samples of a `--family-expr` INFO
  value in the order of its internal hash table. slivar-rs uses pedigree file
  order. The set of samples is the same.
- Warning and error messages on stderr are similar but not identical.
- `SLIVAR_INFO_WHITELIST` and `SLIVAR_FORMAT_WHITELIST` are ignored: fields are
  decoded on demand, so there is nothing to restrict.
- Regular expressions use the Rust `regex` syntax, which has no look-around
  or back-references.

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
