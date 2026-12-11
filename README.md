# slivar-rs

slivar-rs filters and annotates VCF files with expressions, for rare-disease
and family studies: de novo, recessive, compound heterozygous and X-linked
variants, population-frequency annotation, and tables for review. It is a
Rust port of [slivar](https://github.com/brentp/slivar) by Brent Pedersen,
and takes the same command lines and expressions.

Two things are new:

- **Speed.** On the benchmark file, `expr` runs 2.9 to 5.5 times faster than
  upstream slivar, and `ddc` 23 times ([benchmarks](docs/benchmarks.md)).
- **Python.** Filter functions and expressions can be written in Python as
  well as JavaScript ([Python support](docs/python.md)).

Where slivar-rs and upstream give different output, the
[list of differences](docs/differences-from-upstream.md) says so and why.
Most are upstream bugs that slivar-rs does not reproduce. The current status
is in the [release notes](docs/release-notes.md).

## How your functions are run

slivar-rs runs no JavaScript or Python interpreter you have to install.

- **JavaScript** expressions and `--js` files are parsed and evaluated by a
  native engine written in Rust. JavaScript it does not handle (`let`,
  `try`/`catch`, `new Proxy`, ...) runs in QuickJS, an embedded JavaScript
  engine, instead. The switch is automatic and announced on stderr;
  `--js-engine` overrides it. See [JavaScript support](docs/javascript.md).
- **Python** files given with `--py` are translated, when loaded, into the
  same form as JavaScript and evaluated by the same native engine, at about
  the same speed. Only the part of Python that translates cleanly is
  accepted; anything else is refused at load time with its line number. See
  [Python support](docs/python.md).

`js/slivar-functions.js` holds upstream's ready-made inheritance functions
(`denovo`, `recessive`, `x_denovo`, `comphet_side`, `segregating_dominant`,
...), and `py/slivar-functions.py` the same functions in Python. One
differs from upstream: `comphet_side` accepts a hemizygous parent as a
transmitting side (see
[differences-from-upstream.md](docs/differences-from-upstream.md)).

## Install

From source, with Rust, a C compiler and libclang installed:

    cargo build --release
    # the binary is target/release/slivar-rs

For Linux clusters, `scripts/build-static.sh` builds a binary with no shared
libraries that runs on any Linux of the same architecture (kernel 3.2 or
newer). Build requirements and the test suite are in
[docs/development.md](docs/development.md).

## Quick start

Find de novo and recessive candidates in a trio, pair up compound
heterozygotes, and write a table for review:

    slivar-rs expr -v trio.vcf.gz --ped trio.ped \
        --js js/slivar-functions.js \
        --info "variant.FILTER == 'PASS'" \
        --trio "denovo:denovo(kid, mom, dad)" \
        --trio "recessive:recessive(kid, mom, dad)" \
        --trio "comphet_side:comphet_side(kid, mom, dad)" \
        --pass-only -o candidates.vcf

    slivar-rs compound-hets -v candidates.vcf --ped trio.ped \
        -s comphet_side -s denovo > with-comphets.vcf

    slivar-rs tsv -c BCSQ --ped trio.ped \
        -s denovo -s recessive -s slivar_comphet \
        with-comphets.vcf > candidates.tsv

`compound-hets` and `tsv` need a gene annotation in the VCF (CSQ from VEP,
BCSQ from bcftools csq, or ANN from snpEff).

## The subcommands

| subcommand | what it does |
|---|---|
| [`expr`](#expr) | filter and annotate variants with expressions on INFO, trios, samples, families and groups |
| [`make-gnotate`](#make-gnotate) | build a compact annotation archive (gnotate) from VCFs, for example population frequencies |
| [`compound-hets`](#compound-hets) | pair heterozygous variants within a gene into compound heterozygotes |
| [`tsv`](#tsv) | turn a filtered VCF into a table, one row per variant, sample and inheritance mode |
| [`duo-del`](#duo-del) | find de novo deletions in parent-child duos from SNP genotypes |
| [`ddc`](#ddc) | choose quality cutoffs from the data (data-driven cutoffs), as an HTML page |
| [`eval`](#eval) | evaluate expressions without a VCF, to try a functions file out |

`slivar-rs <subcommand> --help` lists every option.

### expr

`expr` reads a VCF or BCF, evaluates expressions on each variant and writes
the variant out. Each named expression that passes adds an INFO field with
the ids of the samples it passed for (`denovo=HG002`). With `--pass-only`,
only variants that pass at least one expression are written; with `-o`, the
output goes to a file (VCF, or BCF when the name ends in `.bcf`).

**On the variant only** (`--info`), for example rare variants that passed
the caller's filters:

    slivar-rs expr -v cohort.vcf.gz \
        --info "variant.FILTER == 'PASS' && INFO.AF[0] < 0.01" \
        --pass-only -o rare.vcf

`--info` acts as a pre-filter: when it is given, the other expressions are
evaluated only on variants where it passes (or where it fails with an error,
as upstream).

**On each trio** (`--trio name:expression`). The pedigree (`--ped`) defines
the trios; `kid`, `mom` and `dad` are available:

    slivar-rs expr -v trio.vcf.gz --ped trio.ped --pass-only \
        --trio "denovo:kid.het && mom.hom_ref && dad.hom_ref && kid.GQ > 20 && mom.GQ > 20 && dad.GQ > 20 && kid.AB > 0.25"

**On each sample** (`--sample-expr name:expression`); `sample` is available.
As upstream, it needs a pedigree or a groups file to know the samples:

    slivar-rs expr -v cohort.vcf.gz --ped cohort.ped --pass-only \
        --sample-expr "high_quality_het:sample.het && sample.GQ > 20 && sample.DP > 10"

**On each family** (`--family-expr name:expression`); `fam` is the array of
the family's samples:

    slivar-rs expr -v family.vcf.gz --ped family.ped --pass-only \
        --js js/slivar-functions.js \
        --family-expr "dominant:fam.every(segregating_dominant)"

**On groups you define** (`--group-expr`, with `-a` naming a file of
groups). The header line names the roles, each following line lists the
sample ids that fill them; the expression uses the role names:

    $ cat groups.txt
    #kid	mom	dad
    HG002	HG004	HG003

    slivar-rs expr -v trio.vcf.gz -a groups.txt --pass-only \
        --group-expr "denovo:kid.het && mom.hom_ref && dad.hom_ref"

**With functions from a file.** `--js` loads JavaScript, `--py` Python; with
`--py` alone the command-line expressions are Python too:

    slivar-rs expr -v trio.vcf.gz --ped trio.ped --pass-only \
        --py py/slivar-functions.py \
        --info "variant.FILTER == 'PASS'" \
        --trio "denovo:denovo(kid, mom, dad)" \
        --family-expr "dominant:all(segregating_dominant(s) for s in fam)"

**With annotation archives** (`-g`, built by `make-gnotate`). The archive's
fields are added to INFO before the expressions run:

    slivar-rs expr -v trio.vcf.gz --ped trio.ped -g gnomad.zip \
        --info "INFO.gnomad_popmax_af < 0.001" \
        --js js/slivar-functions.js \
        --trio "denovo:denovo(kid, mom, dad)" --pass-only

**Restricting the regions.** `--region` takes a region (`chr1`,
`chr1:1000-2000`) or a BED file, and needs an indexed input; `-x` skips the
regions of a BED file, for example low-complexity regions:

    slivar-rs expr -v cohort.vcf.gz --region exome.bed -x lcr.bed \
        --info "variant.FILTER == 'PASS'" --pass-only

Other options: `--skip-non-variable` skips variants where no sample carries
an alternate allele; `--js-engine` chooses the JavaScript engine
([details](docs/javascript.md#choosing-the-engine)).

### make-gnotate

`make-gnotate` builds a gnotate archive: a compact, fast-to-load zip file of
selected INFO fields from one or more VCFs, keyed by position and allele.
Each `-f source:destination` copies one field; a third part, `max`, `min` or
`sum`, says how to combine values when several VCFs are given
(`-f AF:gnomad_af:max`), and an optional fourth part sets the default value.
For example:

    slivar-rs make-gnotate --prefix gnomad \
        -f AF_popmax:gnomad_popmax_af -f nhomalt:gnomad_nhomalt \
        -m "gnomAD v4.1, see gnomad.broadinstitute.org" \
        gnomad.exomes.vcf.gz gnomad.genomes.vcf.gz

This writes `gnomad.zip`, to use with `expr -g gnomad.zip` and
`duo-del -g`.

### compound-hets

`compound-hets` pairs heterozygous variants in the same gene, one inherited
from each parent, and writes them with a `slivar_comphet` INFO field. Run it
on the output of `expr`: `-s` names the INFO fields that list the samples
which passed earlier filters, typically a lenient heterozygous filter
(`comphet_side`) and de novo calls:

    slivar-rs compound-hets -v candidates.vcf --ped trio.ped \
        -s comphet_side -s denovo > with-comphets.vcf

Variants with low-impact consequences are skipped; `--skip` changes the
list, `--skip NONE` keeps everything. `--allow-non-trios` also reports pairs
for samples without both parents in the VCF.

### tsv

`tsv` turns a filtered VCF into a tab-separated table for review: one row per
variant, sample and inheritance mode, with genotypes of the family, depth,
allele balance, gene and consequence:

    slivar-rs tsv --ped trio.ped -c BCSQ \
        -s denovo -s recessive -s slivar_comphet \
        -i gnomad_popmax_af -i QUAL \
        -g gene-descriptions.txt \
        with-comphets.vcf > candidates.tsv

`-c` names the consequence field (CSQ, BCSQ or ANN), `-s` the inheritance
modes to report, `-i` extra INFO fields as columns, `--csq-column` extra
sub-fields of the consequence, and `-g` a tab-separated file of gene names
and descriptions.

### duo-del

`duo-del` looks for de novo deletions in parent-child duos: runs of confident
SNP calls where the parent's allele did not reach the child. It writes a
BED-like table, one candidate deletion per line:

    slivar-rs duo-del --ped family.ped -x lcr.bed -g gnomad.zip \
        -s 3 -S 50 cohort.vcf.gz > deletions.bed

`-s` is the minimum number of sites in a run, `-S` the minimum size in base
pairs, `--affected-only` keeps calls for affected children only.

### ddc

`ddc` (data-driven cutoffs) helps choose quality thresholds. It plots, for up
to four trios, the values of chosen INFO and FORMAT fields for inherited
variants against Mendelian violations, so you can see where a cutoff
separates the two. The output is an HTML page:

    slivar-rs ddc --chrom chr15 \
        --info-fields QD,FS,MQ \
        --fmt-fields GQ,DP,AB \
        --html cutoffs.html trio.vcf.gz trio.ped

`--chrom` limits the run to one chromosome (default `chr15`; `-3` for all,
for exomes).

### eval

`eval` evaluates expressions without a VCF and prints one result per line,
to try a functions file before a long run:

    slivar-rs eval --py my-functions.py 'my_score(3, 4)' 'round(2.675, 2)'
    slivar-rs eval --js my-functions.js -f expressions.txt

## What expressions can read

| name | what it is |
|---|---|
| `variant` | `CHROM`, `POS` (1-based), `start` (0-based), `stop`, `REF`, `ALT` (array), `ID`, `QUAL`, `FILTER`, `is_multiallelic`, and over all samples `aaf`, `call_rate`, `hwe_score`, `num_hom_ref`, `num_het`, `num_hom_alt`, `num_unknown` |
| `INFO` | the INFO fields of the record, by name (`INFO.DP`, `INFO.AF[0]`); a Flag is `true`; also `INFO.impactful`, `INFO.genic` and `INFO.highest_impact_order`, computed from CSQ, BCSQ or ANN |
| `sample`, `kid`, `mom`, `dad`, members of `fam` | `id`, `sex`, `affected`, `phenotype`, `mom`, `dad`, `kids`; from the genotype `hom_ref`, `het`, `hom_alt`, `unknown`, `alts` (0, 1 or 2 at a biallelic site, -1 when missing), `hemi` and `ploidy` (a haploid `1` is `hom_alt` with `alts` 2, and `hemi`), `GT`, `AB` (allele balance); and every FORMAT field by name (`GQ`, `DP`, `AD`, ...) |
| `ImpactOrder` | the rank of each consequence term, to compare with `INFO.highest_impact_order` |
| `VCF` | the names of the consequence sub-fields, as `VCF.CSQ`, `VCF.BCSQ` or `VCF.ANN` |

A field a record does not have is an error for that variant only, and the
variant does not pass. Test for it first when it can be absent:
`'AF' in INFO && INFO.AF[0] < 0.01`, or in Python
`'AF' in INFO and INFO.AF[0] < 0.01`. An expression passes only when its
value is `true`.

`sample.hemi` says only that the call has one allele. For "a male,
hemizygous on X", combine it with the pedigree sex and the chromosome:

    sample.sex == 'male' && (variant.CHROM == 'chrX' || variant.CHROM == 'X') && sample.hemi

or in Python `sample.sex == 'male' and variant.CHROM in ('chrX', 'X') and
sample.hemi`. With `sample.ploidy == 2 && !sample.unknown` (Python:
`sample.ploidy == 2 and not sample.unknown`) in place of `sample.hemi`,
the same line finds a male called diploid on X by a sex-blind caller. `expr` reports
once per run, on stderr, a pedigree female with a called haploid genotype
on X.

## Documentation

- [JavaScript support](docs/javascript.md): the two engines, what each
  accepts, limits.
- [Python support](docs/python.md): the accepted subset, what is refused,
  differences from CPython.
- [Differences from upstream slivar](docs/differences-from-upstream.md).
- [Benchmarks](docs/benchmarks.md).
- [Release notes](docs/release-notes.md): status, how it was checked, what is
  not done yet.
- [Building, testing and releasing](docs/development.md).

## License and attribution

MIT. slivar-rs is a port of [slivar](https://github.com/brentp/slivar)
(MIT, Brent Pedersen). Test data under `tests/data/`, the files in `js/` and
the `ddc` page template come from upstream; see `LICENSE-upstream-slivar`.
