# Differences from upstream slivar

slivar-rs is compared with upstream slivar 0.3.4 (release binary, sha256
`db311a0c041014b9df434855fdbf9984e8a02e3b1f3a38937b7690f3b14e5039`). On
everything not listed here the two programs give the same output; the
[release notes](release-notes.md#how-it-was-checked) say how that was
checked.

Most differences fall in two groups. Where upstream has a bug that produces
wrong values, slivar-rs gives the correct value and the difference is listed.
A few upstream behaviours that look odd are copied on purpose, because other
tools read those values; they are listed too, under
[Copied on purpose](#copied-on-purpose).

Python has no upstream counterpart; how it differs from CPython is in
[python.md](python.md#differences-from-cpython).

## Genotypes and fields

- **Haploid calls** (`1`, `0`, `.`: males on X and Y outside the
  pseudoautosomal regions, mitochondria, any sex-aware caller). Upstream
  has no notion of ploidy. In a record where every call is haploid, `1` is
  `het`; in a record that mixes haploid and diploid calls (a male next to a
  female), htslib pads the haploid call and upstream reads it as `unknown`,
  so every male X call in a joint VCF is lost unless the VCF goes through
  `bcftools +fixploidy -f 2` first. slivar-rs reads each sample's own
  alleles:

  | call | `alts` | `hom_ref` | `het` | `hom_alt` | `unknown` | `hemi` | `ploidy` |
  |---|---|---|---|---|---|---|---|
  | `0` | 0 | true | | | | true | 1 |
  | `1` (or `2`, ...) | 2 | | | true | | true | 1 |
  | `.` | -1 | | | | true | | 1 |
  | `0/1` | 1 | | true | | | | 2 |
  | `1/1` | 2 | | | true | | | 2 |

  `alts` is upstream's genotype class (0 hom-ref, 1 het, 2 hom-alt, -1
  unknown), so a hemizygous alternate is 2: the value it has after
  `+fixploidy -f 2`, and the value expressions such as `kid.alts == 2`
  (`uniparent_disomy`) rely on. Two attributes are new: `sample.hemi` (the call has one allele and it is
  called) and `sample.ploidy` (the number of alleles in the call, `./.`
  counting 2). Both come from the GT alone: a female with a haploid X call
  is `hemi`, a male with a diploid X call is not, and haploid MT calls are
  `hemi`. In a record with GT they hide a FORMAT field named `hemi` or
  `ploidy`. `sample.GT` has as many entries as the call has alleles,
  without the padding upstream shows as -2147483647 (so a diploid call in
  a record that also has a triploid one has 2 entries, not 3).

  The shipped functions (`x_recessive`, `uniparent_disomy`,
  `segregating_recessive`, ...) give the same answer on a sex-aware VCF and
  on the sex-blind VCF of the same site (tests/ploidy.rs checks them): a
  hemizygous alternate passes `hq1` through the `hom_alt` branch (AB above
  0.98), not the `het` band. The one exception is `comphet_side` (through
  `solo_ch_het_side`): a hemizygous parent carrying the first alternate is
  a transmitting side, a diploid `1/1` parent is not, as in upstream; see
  below.

  `variant.aaf` is alternate alleles over alleles, summed over the samples
  of class 0, 1 or 2: 3 of 6 for `0`, `0/1`, `1`, `0/1`. A call's alternates
  are upstream's sum of allele indices (`0/2` counts 2), capped at its
  number of alleles (a haploid `2` counts 1), so the value never exceeds 1
  and with diploid calls only it is upstream's. `num_hom_alt` includes
  hemizygous alternates and `call_rate` counts a haploid `.` as missing.
  `hwe_score` keeps upstream's formula on the hom-ref, het and hom-alt
  counts, fed with this `aaf`; it does not model hemizygous samples. Calls
  with more than two alleles are read as upstream reads them: `alts` is the
  sum of allele indices, so `0/1/1` is `hom_alt` (and counts 2 of 3 alleles
  in `aaf`) and `1/1/1` is `unknown`.

  `tsv` and `compound-hets` use the same classes, so the genotype column
  prints 2 for a hemizygous alternate and a hemizygous kid is never a
  compound heterozygote. A hemizygous parent carrying the first ALT is read
  as transmitting one allele: a daughter het at one site from her hemizygous
  father and het at another from her mother is a compound heterozygote, in
  `compound-hets` and in the shipped `comphet_side`. Upstream after
  `+fixploidy -f 2` never pairs it, because the father reads as `1/1`; a
  diploid `1/1` parent keeps that rejection here too, and so does a haploid
  call to another ALT than the first (`2`), which a kid of class 1 cannot
  carry.
  The pair is reported whatever the hemizygous parent's affected status:
  slivar-rs reports the genotype and leaves the interpretation to the
  reader. A healthy hemizygous father carries the variant as his only copy,
  which is evidence against that variant being pathogenic on its own; an
  affected father with a carrier mother is the classic way a daughter gets
  an X-linked recessive disease.
  The pedigree sex of the kid is not consulted: a son called diploid on X
  next to a hemizygous father (an inconsistent call set) can be paired
  through him. `expr` warns once per run when a pedigree female has a
  called (not `.`) haploid genotype on chrX or X; Y and MT are haploid for
  everyone and never warn.
  `duo-del` and `ddc` keep upstream's reading, padding included, so their
  results are those of upstream and of slivar-rs 0.1.0: a haploid call next
  to diploid ones is unknown there; a haploid `1` is het when the record has
  a call with more than two alleles or when every call is haploid (a haploid
  `0` stays hom-ref). `duo-del` skips X and MT but not Y; `ddc` processes
  MT, and X and Y when asked with `--chrom`. The first record with a called
  haploid allele next to diploid calls prints a warning; the other cases do
  not.
- **Stale values.** When a record has no AD field (or a mis-sized one),
  upstream still serves `sample.AB` from the previous record; when a record
  has no GT, it serves the previous record's `het`, `hom_ref`, `alts` and
  `variant.aaf`. slivar-rs raises "unknown attribute" for that sample and
  variant instead. That counts as an expression error, and the run stops if
  more than 20% of variants fail after the first 1,000.
- **Flag written with a value** (`DB=1`): `tsv`, `ddc` and `duo-del` treat it
  as not set, as upstream does. `expr` treats it as set, where upstream stops
  with an error.
- **`SLIVAR_INFO_WHITELIST` and `SLIVAR_FORMAT_WHITELIST`** are ignored:
  fields are decoded only when an expression reads them, so there is nothing
  to restrict.
- **Text that is not UTF-8.** Headers are read as they are. Elsewhere
  (sample ids in the pedigree, contig names, INFO text copied into `tsv` or
  `slivar_comphet`) an odd byte is replaced with the Unicode replacement
  character in the output, and file paths must be valid UTF-8.

## JavaScript

### Both engines

- Regular expressions use the Rust `regex` syntax, which has no look-around
  or back-references.
- `Math.cbrt` differs from upstream in the last digit for about 7% of inputs
  (`Math.cbrt(232)`); exact cubes such as 27 give the exact root. Other
  `Math` functions use the C library of the build.

### Native engine

- It accepts some syntax upstream's engine rejects: arrow functions,
  `for...of`, template literals, `Array.includes`, `find` and `findIndex`.
- It refuses some JavaScript upstream accepts (`let`, `try`/`catch`,
  `switch`, `JSON`, ...). With the default `--js-engine auto` such code runs
  in QuickJS instead; the full list is in
  [javascript.md](javascript.md#the-native-engine).
- `Error(...)` and `new Error(...)` give a string, not an object:
  `new Error('x').message` is undefined, where upstream gives `'x'`.
- Assigning to `INFO`, `variant` or a sample attribute stops the run;
  upstream allows it. QuickJS allows it as upstream does.
- A named function expression can assign to its own name; upstream throws
  "not writable".
- A few strict-mode errors upstream refuses at load are accepted: octal
  literals (`010`), duplicate parameter names.

### QuickJS

QuickJS implements a newer JavaScript than upstream's duktape (ES2023 against
ES5). On JavaScript upstream accepts:

- Numbers turned into text can differ in the last digit. QuickJS rounds a
  tie to even, as the standard says; upstream rounds up.
  `String(variant.QUAL)` gave `125.58999633789062` against upstream's
  `125.58999633789063` on 464 of 9,939 records of the test trio. Comparing
  numbers is not affected; comparing or slicing their text is. The native
  engine prints as upstream.
- A trailing `if` or loop without a value resets the result of a statement
  list (ES2015 completion values), and `const` cannot be reassigned.
- `toFixed` accepts up to 100 digits; upstream and the native engine stop at
  20.
- Methods newer than upstream's engine exist (`includes`, `find`,
  `padStart`), as do `Map`, `Symbol`, `Promise` and `globalThis`. Promise
  callbacks run after the expression has returned its result.
- `Object.keys(INFO)` and `for (k in INFO)` are errors where upstream lists
  the fields, as are `delete` of a real field, `Object.freeze(INFO)` and
  `Object.defineProperty(INFO, ...)`.
- A property added to `Object.prototype` by a `--js` file is not seen
  through `INFO` or a sample.
- In a command-line expression made of several statements, `this` is the
  global object (upstream: undefined), and a `function` declared inside a
  block is not visible after the block.
- With `let`, `const` or `class` at the top of a command-line expression, a
  `function` declared in the same expression is not visible to the other
  expressions.
- `arguments` is defined inside an expression; an error caught with
  `try`/`catch` is an `Error` object where upstream throws a bare value.
- Assigned values: an assigned genotype attribute (`alts`, `het`, `hom_ref`,
  `hom_alt`, `unknown`) can lapse at another variant than upstream's, and a
  string FORMAT field that upstream hides unless given its
  `--allow-fmt-strings` option (`FT`), or a FORMAT field absent from the
  record, is treated as an invented name.
- `'\08'` is refused in a command-line expression (strict mode); a U+2028
  character inside a trailing `//` comment is a syntax error.

## expr

- **`highest_impact_order`:** the numbers follow upstream 0.3.4's
  `default-order.txt`, which added `coding_transcript` and `sequence`.
  Output from upstream 0.3.1 numbers the impacts differently; everything
  else is the same.
- **Truncated or corrupt input read with `--region`:** upstream stops at the
  damage and exits 0 with part of the variants. slivar-rs exits with an
  error.
- **`--exclude`:** upstream stops reading the BED at the first blank line;
  slivar-rs reads all of it. A line whose start is after its end is an
  error.
- **A sample id listed under two families:** the family id reported for a
  `--family-expr` match can differ, because upstream's family order comes
  from a hash table.
- **`-g` with a field the VCF already declares with another type:** slivar-rs
  stops with an error. Upstream also fails, later.

## compound-hets

- A record without GT: upstream uses leftover genotypes. slivar-rs skips the
  record with a warning.
- A malformed line in the VCF (blank line, bad POS, wrong number of sample
  columns): upstream skips it and exits 0. slivar-rs stops with an error, as
  upstream `expr` does.

## tsv

- **Column alignment without `-c`:** upstream writes two empty cells after
  the INFO columns and trailing empty cells (one, plus one per `-g` file), so
  the values sit two columns to the right of their headers. slivar-rs writes
  rows that line up with the header.
- **Depth and allele balance:** upstream reads AD as two values per sample,
  so at a site with several alternate alleles every sample after the first
  gets numbers from its neighbours; a missing AD prints as depth 1 or
  -2147483648 and balance -2.14748e+09. slivar-rs reads one value per allele:
  depth is the sum over all alleles, allele balance is the share of reads on
  any alternate allele, and a sample without AD gets `.`. At sites with one
  alternate allele and AD present the two programs agree.
- **GQ:** upstream prints -2147483648.0 for a missing GQ and `.` for every GQ
  declared as Float. slivar-rs prints `.` for missing values and the value
  otherwise.
- **A record without GT:** upstream prints leftover numbers in the genotype
  column; slivar-rs prints `.`.
- **Consequence entries that lack the gene or consequence column** (bcftools
  csq writes `@position` back-references): upstream crashes or runs out of
  memory. slivar-rs leaves such entries out, as `compound-hets` does in both
  programs.
- **The same `--csq-column` twice:** upstream names it twice in the header
  and writes the value once; slivar-rs writes it twice.
- **A malformed line in the VCF:** upstream skips it and exits 0. slivar-rs
  stops with an error.

## duo-del

- A record without GT: upstream reuses the previous record's genotypes;
  slivar-rs skips the record.
- A parent named in the pedigree but absent from the VCF forms no duo.
- Depths above 65,535 at every sample of a site: the normalised depth of that
  site is not a number. Upstream prints `-nan` or a median taken from the
  other sites; slivar-rs prints `NaN`.

## ddc

- **More than four trios:** upstream draws four at random, so two runs
  differ. slivar-rs takes the first four in VCF order.
- **Missing numbers:** upstream writes `nan` (and `var trios = ];` when
  there is no trio), which is not JavaScript, so the page does not load.
  slivar-rs writes `NaN` and `[]`.
- **Allele balance and GQ-from-PL at sites with several alternate alleles:**
  upstream reads AD as two and PL as three values per sample. slivar-rs reads
  the sample's own values. A record without GT is skipped.
- **Missing PL values, when GQ has to be derived from PL:** upstream does
  arithmetic on the missing-value marker and prints 0 or 1 for a sample
  without PL, and the marker itself when only some values are missing.
  slivar-rs uses the values that are present, and prints the marker,
  -2147483648, when fewer than two are.
- **Allele balance with an unusual number of values** (an AB field with
  several values per sample, or AD with one or three values at a site with
  one alternate allele): upstream reads its neighbour's values; slivar-rs
  reads the sample's own.
- **Sample ids** with quotes or backslashes are escaped; upstream writes them
  raw.

## make-gnotate

- **`sum`:** upstream adds the first long allele (REF plus ALT over 13
  bases) of each chromosome to itself, doubling its value. slivar-rs does
  not.
- **`-m`:** upstream discards the message and stores only the date.
  slivar-rs stores both. It also leaves no temporary files next to the
  archive, and writes no archive at all when the run fails.
- **Positions above 268,435,456:** the archive format holds 28 bits of
  position. Upstream wraps larger positions onto small ones, which later
  annotates unrelated sites. slivar-rs stops with an error.
- **Duplicate zip entries:** slivar-rs stops with an error where upstream
  writes duplicates: two fields with the same destination name, two contigs
  that normalise to the same name (`chrM` and `MT`), or a chromosome that
  appears twice in an unsorted first VCF.

## Command line and messages

- `slivar-rs --help`, `-h` and `--version` exit 0, where upstream exits 1;
  `help` as a subcommand exists only in slivar-rs. Help for a subcommand
  called without arguments goes to stderr (upstream: stdout).
- Short options follow the usual conventions (`-s2` and `-as 2` are
  accepted; upstream's parser refuses them), and `-s 1_0` is refused.
- Pedigree files separated by spaces: upstream requires tabs and stops.
  slivar-rs accepts spaces when a line has no tab.
- A closed output pipe (`| head`) ends the run quietly with exit 0.
- Warning and error messages on stderr are similar but not identical.

## htslib version

slivar-rs builds htslib 1.19.1; the upstream binary uses 1.22.1. The one
behaviour change found so far that affects results, record length from
`SVLEN` (it drives `variant.stop` and `--exclude`), is reimplemented and
tested. A record with a duplicated FORMAT key (`GT:GT`) is written
differently, and other differences may exist. Region queries still use the
bundled version's notion of where a structural variant ends. Remote files
(`http://`, `s3://`) are not supported: htslib is compiled without libcurl.

## Copied on purpose

These upstream behaviours look odd but are kept, because other tools read
the values:

- The `tsv` genotype column and `sample.alts` are the sum of allele indices
  (`1/2` gives 3).
- The `compound-hets` summary counts each pair twice.
- A variant in two genes is written once by `compound-hets`, with the pairs
  of one gene only.
- In `ddc`, a missing integer FORMAT value appears in the page as
  -2147483648; when a requested FORMAT field is absent from a record, that
  trio's column gets no entry for it; for a field with several values per
  sample (AD, PL) the value taken is not the kid's.
