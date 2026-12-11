# JavaScript in slivar-rs

slivar-rs runs JavaScript in one of two engines. The native engine is the
default and the fast one: it parses expressions and `--js` files with
[oxc](https://oxc.rs) and evaluates them in Rust. QuickJS is the fallback for
JavaScript the native engine does not handle. Upstream slivar embeds duktape,
an ES5 engine; most filters written for upstream run unchanged in the native
engine.

How each engine compares with upstream, case by case, is in
[differences-from-upstream.md](differences-from-upstream.md). Timings are in
[benchmarks.md](benchmarks.md).

## Choosing the engine

`expr` and `eval` take `--js-engine`:

| value | what runs |
|---|---|
| `auto` (default) | the native engine, or QuickJS if the native engine refuses anything when the expressions and `--js` files are loaded |
| `native` | the native engine only; a refused construct is an error |
| `quickjs` | QuickJS for everything |

The choice is made once per run, for all expressions and `--js` files
together. When `auto` falls back, a line on stderr says so and names the
construct that was refused. `js/csq.js`, which uses `new Proxy`, loads this
way.

Two consequences of `auto`:

- A method the native engine lacks (`padStart`, `flatMap`) is only found when
  an expression first calls it, after loading. The run then stops with a
  message that names `--js-engine quickjs`; rerun with that option.
- slivar-rs accepts JavaScript upstream refuses (`let`, classes,
  destructuring), because QuickJS runs it. To check that a filter stays
  within what the native engine runs, and so within what upstream is closest
  to, use `--js-engine native`.

Python functions (`--py`) cannot be combined with `--js-engine quickjs`.

## How expressions are run

Command-line expressions run in strict mode and `--js` files in sloppy mode,
as upstream. FORMAT and INFO fields are decoded only when an expression reads
them, so a field nobody reads costs nothing. An expression selects a variant,
trio, sample or family only when its value is `true`.

An expression that throws, or reads a field the record does not have, is an
error for that variant only; the run goes on, as upstream, and stops if more
than 20% of variants fail after the first 1,000. A JavaScript feature an
engine does not support is different: it stops the run, so that a filter
never turns into "no variant matched" without saying why.

## The native engine

Supported:

- `var`; functions as declarations, expressions and arrows; closures and
  recursion, including a named function expression that calls itself
- `if`/`else`, `for`, `for...of`, `while`, `do...while`, `break`,
  `continue`, `return`, `throw`
- arithmetic, comparison, logical and bitwise operators, `in`, `typeof`,
  `void`, `delete obj.prop`, the ternary operator
- object and array literals, template literals, regular expression literals
- the common methods of arrays, strings and numbers, and of `Math`
- `parseFloat`, `parseInt`, `isNaN`, `isFinite`, `Array.isArray`,
  `Object.keys`, `Error(...)` and `new Error(...)`

Refused when loaded, which with `auto` means the run uses QuickJS:

- `let` and `const`, `new` except `new Error`, `this`, classes, getters and
  setters
- `try`/`catch`, `switch`, `for...in`, labels
- spread, destructuring, default parameters, optional chaining, `??`
- generators and `async`
- the globals `JSON`, `Date`, `eval` and `arguments`

Refused when first evaluated, which stops the run:

- methods the engine lacks, for example `padStart`, `flatMap`,
  `Math.random`
- assigning to `INFO`, `variant` or a sample attribute
- the `index` property of a `match` result

Two independent reviews probed these lists with several hundred expressions.
A feature that neither they nor the tests thought of could still slip
through, so report one if you find it.

Things that behave differently from a standard engine:

- `Error(...)` and `new Error(...)` give the text of the error
  (`"Error: x"`), not an object. Throwing one reports the right message, but
  `new Error('x').message` is undefined and `typeof` gives `'string'`.
- Regular expressions use the Rust `regex` syntax, which has no look-around
  and no back-references.
- `toFixed` accepts 0 to 20 digits, as upstream; anything else is a
  RangeError.
- Turning a sample, `INFO` or `variant` into a number or a string
  (`kid + ''`, `kid < 1`, `[kid].join()`) is a TypeError, as upstream.
  Comparing two of them with `==`, or one with `null`, is fine.
- `debug(kid)` prints the error text and the expression goes on, as upstream.

## QuickJS

[QuickJS](https://github.com/quickjs-ng/quickjs) (QuickJS-NG, ES2023) is
embedded through the [rquickjs](https://github.com/DelSkayn/rquickjs) crate,
MIT licensed like slivar-rs. It runs any modern JavaScript, at the cost of
speed: 12.5 s against 7.0 s for the native engine on the seven trio functions
of the benchmark, and 2.5 s against 2.0 s for an inline filter. Both are
still faster than upstream (20.2 s and 8.1 s).

Values assigned to `INFO`, `variant` or a sample (`INFO.x = 5`) follow
upstream's rules: later expressions see the value; an invented name stays
until a variant brings a field of that name; an overwritten field lasts for
its variant; a pedigree attribute (`kid.id`, `kid.mom`) stays for good.

Limits:

- Memory is limited to 1 GiB; the environment variable
  `SLIVAR_QUICKJS_MEMORY_MB` changes it (16 to 1,048,576). Reaching the limit
  stops the run with exit status 1, even if the script catches the error: the
  limit is enforced where QuickJS obtains its memory, not through an
  exception. A reserve lets the script reach its next check, so the process
  can briefly hold about 1.25 times the limit plus 8 MiB; a `catch` or
  `finally` block may run in that time, but nothing it computes is written.
- The JavaScript stack is limited to 16 MiB. Too deep a recursion is an
  ordinary per-variant error.
- Nothing interrupts `while (true) {}`, nor a promise callback that keeps
  scheduling itself; the same holds for upstream and the native engine.
- QuickJS leaks about 100 KB each time a BigInt computation fails for size
  (`10n ** BigInt(1000000)` inside a `try`). The leak counts against the
  limit, so a run that does this on every variant stops with "ran out of
  memory" after about 10,000 variants.
- Per-variant error messages keep upstream's wording ("error from duktape")
  whichever engine produced them.

The differences from upstream that come from running a newer JavaScript
(number printing, completion values, newer methods, objects that cannot be
listed) are in
[differences-from-upstream.md](differences-from-upstream.md#javascript).

## Trying functions out

`slivar-rs eval` evaluates expressions without a VCF and prints one result
per expression:

    slivar-rs eval --js my-functions.js 'my_score(3, 4)' '[1, 2].map(x => x * 2)'
    slivar-rs eval -f expressions.txt --js-engine native
