# slivar-rs

A Rust port of [slivar](https://github.com/brentp/slivar) (MIT, Brent Pedersen).
Goal: the `expr` subcommand first, with user functions written in JavaScript or
Python compiled to a shared expression tree and evaluated natively.

Status: milestone M7 (in progress). All six upstream subcommands work, and filter functions
can be written in Python as well as JavaScript:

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
- `duo-del` looks for de novo deletions in parent-child duos: runs of
  confident SNP calls where the parent's allele did not reach the child.
- `ddc` (data-driven cutoffs) writes an HTML page with the quality values of
  inherited variants and Mendelian violations in up to four trios. The page
  itself is upstream's.

Checked against upstream slivar 0.3.4:

- 155 of 155 golden cases match (VCF or table output, summary table, exit
  code): 93 for `expr`, 21 for `compound-hets`, 11 for `tsv`, 17 for
  `duo-del`, 13 for `ddc`. Pair ids and record order of `compound-hets` are
  identical, including on a 2,340-variant trio file.
- `duo-del` was also compared on 551 random pedigree and VCF sets written by
  an independent reviewer (about 4,200 calls, groups of up to 50 sites) and
  `ddc` on about 1,000; the only differences are the ones listed below.
- 525 JavaScript probes, each run as an `--info` filter and as a
  `--sample-expr`: 489 behave identically both ways; the other 36 are listed
  with their kind in `tests/golden/js-probes-known-differences.txt`.
- Archives written by `make-gnotate` have the same entries, byte for byte, as
  upstream's for six source data sets (see `tests/gnotate.rs`), apart from
  the two text entries that hold a version and a date. Upstream reads them
  and produces identical annotations.

- Python: 450 expressions give the same result as CPython 3.13, apart from
  70 that are refused or differ on purpose
  (`tests/python/probes-known-differences.txt`), and 52 `expr` runs written
  in Python select exactly the variants upstream selects with the equivalent
  JavaScript (`tests/golden/py-cases.txt`). Two independent reviews compared
  about 700,000 further expressions, format specifications and printed
  floats, and 30,000 generated function calls, with CPython; what they found
  is fixed or listed under "Python functions".

- QuickJS fallback: the 93 JavaScript `expr` cases the native engine runs
  give upstream's output under `--js-engine quickjs` too, as do 508 of the
  516 probe expressions upstream accepts; the other eight are listed in
  `tests/golden/js-probes-quickjs-known-differences.txt`. An independent
  review compared 8,771 further runs with upstream; what it found is fixed
  or listed under "The QuickJS fallback".

Not implemented yet: a Rust-source back end. `docs/benchmarks.md` has the
timings that decide whether it is worth building.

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
`index` property of a `match` result.

`Error(...)` and `new Error(...)` give the text of the error (`"Error: x"`),
not an object: throwing it reports the right message, but
`new Error('x').message` is undefined and `typeof` gives `'string'`.
Upstream gives an object.

### The QuickJS fallback

JavaScript the native engine refuses when it is loaded runs in QuickJS
(ES2023, embedded through the `rquickjs` crate) instead. A line on stderr
says so and names the refused construct. `js/csq.js`, which uses `new Proxy`,
loads this way. The choice is made once per run, for all expressions and
`--js` files together, and `--js-engine` overrides it:

- `auto` (default): native, or QuickJS if the native engine refuses anything
  at load time;
- `native`: never fall back; a refused construct is an error;
- `quickjs`: QuickJS for everything.

What to know before relying on it:

- It is slower on function-heavy runs: 12.5 s against 7.0 s for the seven
  trio functions in `docs/benchmarks.md`, and 2.5 s against 2.0 s for an
  inline filter. It is still faster than upstream (20.2 s and 8.1 s).
- The fallback is decided at load time only. A method the native engine
  lacks (`padStart`, `flatMap`) is found when first evaluated and stops the
  run with a message that names `--js-engine quickjs`.
- With `auto`, slivar-rs accepts JavaScript that upstream refuses (`let`,
  classes, destructuring). Use `--js-engine native` to check that a filter
  stays within what the native engine runs.
- Assigning to `INFO`, `variant` or a sample (`INFO.x = 5`) follows
  upstream: later expressions see the value; an invented name stays until a
  variant brings a field of that name; an overwritten field lasts for its
  variant; a pedigree attribute (`kid.id`, `kid.mom`) stays for good. Two
  corners differ: an assigned genotype attribute (`alts`, `het`, `hom_ref`,
  `hom_alt`, `unknown`) can lapse at another variant than upstream's, and a
  string FORMAT field hidden without `--allow-fmt-strings` (`FT`), or a
  FORMAT field absent from the record, is treated as an invented name. The
  native engine refuses all such assignments.
- Memory is limited to 1 GiB (`SLIVAR_QUICKJS_MEMORY_MB` changes it) and the
  JavaScript stack to 8 MiB. Reaching the memory limit stops the run, even
  if the script catches the error: the limit is enforced where QuickJS
  obtains its memory, not through an exception. A reserve lets the script
  reach its next check, so the process can briefly hold about 1.25 times the
  limit plus 8 MiB; a `catch` or `finally` block may run in that time, but
  nothing it computes is written. Too deep a recursion is an ordinary
  per-variant error.
- QuickJS leaks about 100 KB each time a BigInt computation fails for size
  (`10n ** BigInt(1000000)` in a `try`); the leak counts against the limit,
  so a run that does this on every variant ends with "ran out of memory"
  after about 10,000 variants. As with upstream and
  the native engine, nothing interrupts `while (true) {}`, nor a promise
  callback that keeps scheduling itself.
- Python functions cannot be combined with `--js-engine quickjs`.
- Per-variant error messages keep upstream's wording ("error from duktape")
  whichever engine produced them.

Differences from upstream on JavaScript upstream accepts:

- Numbers turned into text can differ in the last digit. QuickJS follows the
  standard and rounds a tie to even where upstream's engine rounds up:
  `String(variant.QUAL)` gave `125.58999633789062` against upstream's
  `125.58999633789063` on 464 of 9,939 records of the test trio. Comparing
  numbers is not affected; comparing or slicing their text is. The native
  engine prints as upstream.
- A trailing `if` or loop without a value resets the result of a statement
  list (ES2015 completion values), and `const` cannot be reassigned.
- `toFixed` accepts up to 100 digits; upstream and the native engine stop
  at 20.
- Methods newer than upstream's engine exist (`includes`, `find`,
  `padStart`), as do `Map`, `Symbol`, `Promise` and `globalThis`. Promise
  callbacks run after the expression has returned its result.
- `Object.keys(INFO)` and `for (k in INFO)` are errors where upstream lists
  the fields, as are `delete` of a real field, `Object.freeze(INFO)` and
  `Object.defineProperty(INFO, ...)`.
- In a command-line expression made of several statements, `this` is the
  global object (upstream: undefined), and a `function` declared inside a
  block is not visible after the block.
- With `let`, `const` or `class` at the top of a command-line expression,
  a `function` declared in the same expression is not visible to the other
  expressions.
- `arguments` is defined inside an expression; an error caught with
  `try`/`catch` is an `Error` object where upstream throws a bare value.

## Python functions

`--py functions.py` loads functions written in Python, and `--expr-lang py`
(the default when only `--py` is given) makes the command-line expressions
Python too:

    slivar-rs expr -v in.vcf.gz --ped trio.ped --py py/slivar-functions.py \
        --info "INFO.gnomad_af < 0.01 and variant.FILTER == 'PASS'" \
        --trio "denovo:denovo(kid, mom, dad)" \
        --family-expr "dom:all(segregating_dominant(s) for s in fam)"

`py/slivar-functions.py` is the Python version of upstream's
`js/slivar-functions.js`. Python is not run by an interpreter of its own: the
file is translated once, when it is loaded, into the same internal form as
JavaScript and evaluated by the same engine, at about the same speed. `--js`
and `--py` can be given together; the functions of both are visible to each
other. `slivar-rs eval --py functions.py 'expression' ...` evaluates
expressions without a VCF, to try a functions file out.

Only the part of Python that converts cleanly is accepted. Anything else that
can be recognised in the source is refused when the file is loaded, with the
line number and a hint, before any variant is read.

Accepted:

- `def` with `return`, default values that are constants, type annotations
  (ignored), nested functions, closures, `lambda`, recursion (up to 1,000
  calls deep)
- assignment, including `a, b = b, a`, `x[i] = v`, `d["k"] = v` and `+=` and
  its relatives
- `if`/`elif`/`else`, `for` over lists, strings, dictionaries, `range`,
  `enumerate` and `zip`, `while`, `break`, `continue`, `pass`
- `and`, `or`, `not`, comparisons including chains (`0.2 < ab < 0.8`), `in`,
  `not in`, `is None`, `is not None`, and `a if c else b`
- `+ - * / // % **` with Python's results (`-7 // 2` is -4, `-7 % 3` is 2,
  division by zero is an error)
- lists and tuples, indexing with negative positions, slices without a step,
  list comprehensions, and generator expressions as the argument of `any`,
  `all`, `sum`, `min`, `max`, `sorted`, `list`, `len`, `join` or `extend`
- dictionaries with string keys, written as `{"key": value}` literals
- f-strings with `!r`, `!s`, fill, alignment, sign, width, `,` and the
  format types `d`, `f`, `e`, `g`, `%`, `s`
- string methods: `lower`, `upper`, `strip`, `lstrip`, `rstrip`, `split`,
  `rsplit`, `splitlines`, `join`, `replace`, `startswith`, `endswith`, `find`,
  `rfind`, `index`, `count`, `isdigit`, `isalpha`, `isalnum`, `isupper`,
  `islower`, `isspace`, `capitalize`, `title`, `zfill`, `removeprefix`,
  `removesuffix`
- list methods: `append`, `extend`, `insert`, `pop`, `remove`, `index`,
  `count`, `reverse`, `sort`, `copy`, `clear`
- dictionary methods: `get`, `keys`, `values`, `items`, `pop`, `setdefault`,
  `update`, `copy`, `clear`
- `len`, `min`, `max`, `abs`, `round`, `sum`, `any`, `all`, `range`,
  `enumerate`, `zip`, `sorted`, `reversed`, `int`, `float`, `str`, `bool`,
  `list`, `tuple`, `dict()` without arguments, `print` (to stderr)
- `import math` and `math.log`, `log10`, `log2`, `sqrt`, `exp`, `floor`,
  `ceil`, `fabs`, `trunc`, `isnan`, `isinf`, `pow`, `pi`, `e`, `inf`, `nan`
- `raise ValueError("message")` with a built-in exception class, and
  `assert`; both count as an expression error for that variant

Refused when the file is loaded:

- any other `import`, classes, decorators, `try`/`except`, `with`, `match`,
  `global` and `nonlocal`, `del`, generators and `yield`, `async`, `else` on
  a loop, a top-level `if __name__ == "__main__":`
- `*args` and `**kwargs`, keyword arguments to your own functions, default
  values that are not constants, starred forms
- sets, dictionary and set comprehensions, dictionary keys that are not
  string literals, `dict(...)` with arguments, slices with a step
- bitwise operators, `:=`, `is` with anything but `None`
- `%` formatting of a string literal, `.format`, the format types `x`, `b`,
  `o`, `n`, `c`, the `_` and `#` options, nested format specifications, `!a`
- method arguments beyond the common ones (`find(x, start)`,
  `splitlines(True)`, `int(x, base)`, `min(..., key=...)`), methods taken
  from a type (`str.lower`), any method not listed above
- `isinstance` and `type`, `map` and `filter`, `divmod`, `pow`, `repr`, `ord`
  and the other built-ins not listed above; redefining a built-in name at
  module level (inside a function a local variable may be called `id`,
  `type` or `len`, as in Python)
- `math` functions not listed above
- integer literals beyond 2**53
- expressions or statements nested more than 10,000 deep; this counts the
  terms of one long sum or `and`/`or` chain, and the branches of an `elif`
  chain; a comprehension with more than 100 `for` clauses; a dictionary
  literal with more than 50,000 keys
- names that belong to the JavaScript side (`parseInt`, `Math`, ...)

Two things cannot be recognised in the source. `%` formatting where the left
side is a variable holding a string stops the run when it is reached. An
attribute of a plain value (`x.real`) is an error for that variant; only
slivar's own objects (`INFO`, `variant`, samples) have attributes.

Where the result differs from CPython, because every number is a 64-bit float
and tuples are lists:

- A whole number has no decimal point: `str(3.0)` and `f"{6 / 2}"` give `3`,
  where CPython gives `3.0`, and `-0.0` prints as `0`. From 1e16 on a whole
  number prints in exponent form (`str(10**16)` is `1e+16`).
- Because whole floats and integers are the same thing, some things CPython
  refuses for one of them work here: `xs[4 / 2]`, `"ab" * 2.0`,
  `range(3.0)`, `f"{3.0:d}"`, `f"{3:.2}"`.
- Integer arithmetic is exact up to 2**53 and loses precision silently
  beyond it (`3**40 % 7` is wrong); `2**1024` is an OverflowError.
- A negative number raised to a fractional power is a ValueError (CPython
  returns a complex number).
- `(1, 2) == [1, 2]` is true, a tuple prints as a list, and a tuple can be
  changed like a list. `range`, `zip`, `enumerate`, `reversed`, `keys`,
  `values` and `items` return lists, so `len(zip(a, b))` works and
  `range(3) == [0, 1, 2]` is true.
- A default value is evaluated at each call, so only constants are allowed.
- Reading a local variable before it is assigned gives `None`, not an error.
- A list or dictionary changed while a `for` loop runs over it: the loop
  sees it as it was when the loop started.
- Inside an f-string, quotes must differ from the outer ones (the rule of
  Python 3.11 and earlier).
- A list holds at most 10 million items, a string 100 million bytes and a
  dictionary 50,000 keys; beyond that the operation is a MemoryError, also
  for a `range` that CPython would not build in memory. The limits are per
  value: a function that keeps hundreds of such values can still exhaust
  memory, and the program then stops.
- Lists or dictionaries nested more than 50,000 deep cannot be printed or
  compared (RecursionError). A list that contains itself prints as
  `[1, [...]]`, as in CPython. Data nested millions of levels deep (a loop
  doing `x = [x]` five million times) ends the program when it is released.
- A dictionary key that is not a string is never found: `(1, 2) in d` is
  false and `d.get([1], 0)` is 0, where CPython raises TypeError for a list;
  `d[(1, 2)]` is a KeyError. A dictionary built by a `--js` file is not
  subject to the 50,000-key limit.
- NaN: `math.nan in [math.nan]` is false here, and two separate lists or
  dictionaries that each hold `math.nan` are not equal (CPython compares the
  NaN object with itself and says true).
- Negative zero: `0 * -1` is -0.0 here, which shows with the `f`, `e` and `%`
  formats (`f"{0 * -1:.1f}"` is `-0.0`).
- A generator expression is built in full before `sum`, `min`, `max`,
  `sorted` or `join` sees it (`any` and `all` do stop early), so an error in
  a later item is raised even when CPython would have failed earlier on
  something else.
- Text: `isdigit`, `int` and `float` accept ASCII digits only; `capitalize`
  and `title` follow Rust's Unicode case rules, which differ from CPython's
  for a few letters (`"ß".capitalize()`); `!r` escapes control and invisible
  characters but not every code point CPython escapes.
- An expression passes only if its value is `True`. `1`, a non-empty string
  or a non-empty list do not pass; wrap them in `bool(...)`.
- `--js` and `--py` together: a function defined in both files is the
  Python one.

There is no guard against a loop that never ends. Building a long string
with `s += x` in a loop, and dictionaries with thousands of keys, are slower
than in CPython.

As in Python, comparing `None` with `<` or `>` is an error. A field that can
be absent needs a test first: `"AF" in INFO and INFO.AF < 0.01`.

## Known differences from upstream

- Stale values. When a record has no AD field (or a mis-sized one), upstream
  still serves `sample.AB` from the previous record; when a record has no GT,
  it serves the previous record's `het`/`hom_ref`/`alts` and `variant.aaf`.
  slivar-rs raises "unknown attribute" for that sample and variant instead,
  which counts as an expression error (the run stops if more than 20% of
  variants error after the first 1,000).
- `Math.cbrt` differs from upstream in the last digit for about 7% of
  inputs (`Math.cbrt(232)`); exact cubes such as 27 give the exact root.
  Other `Math` functions use the C library of the build.
- `tsv` without `-c`: upstream writes two empty cells after the INFO columns
  and trailing empty cells (one, plus one per `-g` file), so the values sit
  two columns to the right of their headers. slivar-rs writes rows that line
  up with the header.
- `tsv` depth and allele balance. Upstream reads AD as two values per sample,
  so at a site with several alternate alleles every sample after the first
  gets numbers from its neighbours; a missing AD prints as depth 1 or
  -2147483648 and balance -2.14748e+09. slivar-rs reads one value per allele:
  depth is the sum over all alleles, allele balance is the share of reads on
  any alternate allele, and a sample without AD gets `.`. At sites with one
  alternate allele and AD present the two programs agree.
- `tsv` GQ. Upstream prints -2147483648.0 for a missing GQ and `.` for every
  GQ declared as Float. slivar-rs prints `.` for missing values and the value
  otherwise.
- `tsv` and a record without GT: upstream prints leftover numbers in the
  genotype column, slivar-rs prints `.`.
- `tsv` and consequence entries that lack the gene or consequence column
  (bcftools csq writes `@position` back-references): upstream crashes or
  runs out of memory. slivar-rs leaves such entries out, as `compound-hets`
  does in both programs.
- `tsv` with the same `--csq-column` twice: upstream names it twice in the
  header and writes the value once; slivar-rs writes it twice.
- `compound-hets` and a record without GT: upstream uses leftover genotypes.
  slivar-rs skips the record with a warning.
- A malformed line in the VCF (blank line, bad POS, wrong number of sample
  columns): upstream `compound-hets` and `tsv` skip it and exit 0, although
  upstream `expr` stops. slivar-rs stops with an error in all three.
- `duo-del` and a record without GT: upstream reuses the previous record's
  genotypes; slivar-rs skips the record. A parent named in the pedigree but
  absent from the VCF forms no duo.
- `ddc` with more than four trios: upstream draws four at random, so two
  runs differ. slivar-rs takes the first four in VCF order.
- `ddc` and missing numbers: upstream writes `nan` (and `var trios = ];`
  when there is no trio), which is not JavaScript, so the page does not load.
  slivar-rs writes `NaN` and `[]`.
- `ddc` allele balance and GQ-from-PL at sites with several alternate
  alleles: upstream reads AD as two and PL as three values per sample.
  slivar-rs reads the sample's own values. A record without GT is skipped.
- `ddc` and missing PL values, when GQ has to be derived from PL: upstream
  does arithmetic on the missing-value marker and prints 0 or 1 for a sample
  without PL, and the marker itself when only some values are missing.
  slivar-rs uses the values that are present, and prints the marker,
  -2147483648, when fewer than two are.
- `ddc` allele balance with an unusual number of values: an AB field with
  several values per sample, or AD with one or three values at a site with
  one alternate allele. Upstream reads its neighbour's values; slivar-rs
  reads the sample's own.
- `ddc` copies these upstream behaviours on purpose: a missing integer
  FORMAT value appears in the page as -2147483648; when a requested FORMAT
  field is absent from a record, that trio's column gets no entry for it;
  for a field with several values per sample (AD, PL) the value taken is not
  the kid's.
- `ddc` escapes quotes and backslashes in sample ids; upstream writes them
  raw.
- `duo-del` with depths above 65,535 at every sample of a site: the
  normalised depth of that site is not a number. Upstream prints `-nan` or a
  median taken from the other sites; slivar-rs prints `NaN`.
- Exit codes: `slivar-rs --help`, `-h` and `--version` exit 0, where
  upstream exits 1; `help` as a subcommand exists only in slivar-rs. Help for
  a subcommand called without arguments goes to stderr (upstream: stdout).
- Short options follow the usual conventions (`-s2`, `-as 2` are accepted;
  upstream's parser refuses them), and `-s 1_0` is refused.
- A Flag INFO field written with a value (`DB=1`): `tsv`, `ddc` and
  `duo-del` treat it as not set, as upstream does. `expr` treats it as set,
  where upstream stops with an error.
- Text that is not UTF-8. Headers are read as they are. Elsewhere (sample
  ids in the pedigree, contig names, INFO text copied into `tsv` or
  `slivar_comphet`) an odd byte is replaced with the Unicode replacement
  character in the output, and file paths must be valid UTF-8.
- A closed output pipe (`| head`) ends the run quietly with exit 0.
- Copied from upstream on purpose, because other tools read these values:
  the `tsv` genotype column and `sample.alts` are the sum of allele indices
  (`1/2` gives 3); the `compound-hets` summary counts each pair twice; a
  variant in two genes is written once, with the pairs of one gene only.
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

Requires a C compiler and libclang (`libclang-dev` on Debian and Ubuntu,
`clang-devel` on RHEL and Rocky; Xcode's on macOS): `rust-htslib` compiles
htslib and zlib from source and generates its bindings with bindgen.

### Static Linux binary

    scripts/build-static.sh --test

builds a binary with no shared libraries, runs the whole test suite on it
and copies that same file to `dist/` with its SHA-256. It runs on any Linux of the
same architecture with kernel 3.2 or newer, which covers the usual cluster
images. It needs the static C library (`libc6-dev` on Debian and Ubuntu,
`glibc-static` on RHEL and Rocky). Remote files (`http://`, `s3://`) are not
supported by any build: htslib is compiled without libcurl.

### Continuous integration

`.github/workflows/ci.yml` runs on GitHub once the repository is pushed:
lint and tests on pushes to `main` and on pull requests, then the static
build for x86-64 and arm64 with the tests run against the binary. A tag
equal to `v` plus the version in `Cargo.toml` also builds and tests on macOS
(arm64) and attaches the three binaries to a draft release (any other tag
starting with `v` fails right after checkout), which stays
private until published by hand. The macOS job runs for tags and manual
starts only, because macOS minutes are billed at ten times the Linux rate on
a private repository. The workflow has not run yet: it cannot be tested
before the repository is on GitHub.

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
