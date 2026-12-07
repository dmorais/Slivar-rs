# Python in slivar-rs

Upstream slivar takes JavaScript only. slivar-rs also accepts filter
functions and expressions written in Python. `--py functions.py` loads a
file of Python functions, and `--expr-lang py` makes the command-line
expressions Python too; it is the default when `--py` is given without
`--js`.

    slivar-rs expr -v in.vcf.gz --ped trio.ped --py py/slivar-functions.py \
        --info "INFO.gnomad_af < 0.01 and variant.FILTER == 'PASS'" \
        --trio "denovo:denovo(kid, mom, dad)" \
        --family-expr "dom:all(segregating_dominant(s) for s in fam)"

`py/slivar-functions.py` is the Python version of upstream's
`js/slivar-functions.js`, with the same function names.

## How it works

No Python interpreter is involved, and Python does not need to be installed.
When the file is loaded, slivar-rs parses it with
[rustpython-parser](https://github.com/RustPython/Parser) and translates it
into the same internal form as JavaScript; the native engine then evaluates
it, with Python's own rules for arithmetic, comparison, truth and text. Speed
is about the same as JavaScript (see [benchmarks.md](benchmarks.md)).

Only the part of Python that translates cleanly is accepted. Anything else
that can be recognised in the source is refused when the file is loaded,
with the line number and a hint, before any variant is read.

`--js` and `--py` can be given together; the functions of each file are
visible to the other. A function defined in both is the Python one.

`slivar-rs eval --py functions.py 'expression' ...` evaluates Python
expressions without a VCF, to try a functions file out.

## Accepted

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
- built-ins: `len`, `min`, `max`, `abs`, `round`, `sum`, `any`, `all`,
  `range`, `enumerate`, `zip`, `sorted`, `reversed`, `int`, `float`, `str`,
  `bool`, `list`, `tuple`, `dict()` without arguments, `print` (to stderr)
- `import math` and `math.log`, `log10`, `log2`, `sqrt`, `exp`, `floor`,
  `ceil`, `fabs`, `trunc`, `isnan`, `isinf`, `pow`, `pi`, `e`, `inf`, `nan`
- `raise ValueError("message")` with a built-in exception class, and
  `assert`; both count as an expression error for that variant

## Refused when the file is loaded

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
  and the other built-ins not listed above
- redefining a built-in name at module level; inside a function a local
  variable may be called `id`, `type` or `len`, as in Python
- `math` functions not listed above
- integer literals beyond 2**53
- expressions or statements nested more than 10,000 deep (this counts the
  terms of one long sum or `and`/`or` chain, and the branches of an `elif`
  chain), a comprehension with more than 100 `for` clauses, a dictionary
  literal with more than 50,000 keys
- names that belong to the JavaScript side (`parseInt`, `Math`, ...)

Two things cannot be recognised in the source. `%` formatting where the left
side is a variable holding a string stops the run when it is reached. An
attribute of a plain value (`x.real`) is an error for that variant; only
slivar's own objects (`INFO`, `variant`, samples) have attributes.

## Writing filters in Python

An expression passes only if its value is `True`. `1`, a non-empty string or
a non-empty list do not pass; wrap them in `bool(...)`.

As in Python, comparing `None` with `<` or `>` is an error. A field that can
be absent needs a test first:

    --info "'AF' in INFO and INFO.AF < 0.01"

## Differences from CPython

Every number is a 64-bit float, and tuples are lists. Where that, or the
translation, makes the result differ from CPython 3.13:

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

There is no guard against a loop that never ends. Building a long string
with `s += x` in a loop, and dictionaries with thousands of keys, are slower
than in CPython.

## How it was checked

450 probe expressions give CPython 3.13's result, apart from 70 that are
refused or differ on purpose (`tests/python/probes-known-differences.txt`).
52 `expr` runs written in Python select exactly the variants upstream selects
with the equivalent JavaScript (`tests/golden/py-cases.txt`). Independent
reviews compared about 700,000 further expressions, format specifications
and printed floats, and 30,000 generated function calls, with CPython.
