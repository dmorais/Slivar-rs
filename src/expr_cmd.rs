//! The `expr` subcommand: filter and annotate variants with expressions.

use crate::evaluator::{self, Config, Evaluator, NamedExpr};
use crate::gnotate::Gnotater;
use crate::{groups, impact, ped};
use anyhow::{anyhow, bail, Context, Result};
use clap::Args;
use crate::vcfio::{VcfReader, VcfWriter};
use std::io::Read as _;

#[derive(Args, Debug)]
pub struct ExprArgs {
    /// path to VCF/BCF
    #[arg(short = 'v', long)]
    pub vcf: String,
    /// optional region to limit evaluation. e.g. chr1 or 1:222-333 (or a BED file of regions)
    #[arg(long)]
    pub region: Option<String>,
    /// BED file of exclude regions
    #[arg(short = 'x', long)]
    pub exclude: Option<String>,
    /// path to javascript functions to expose to expressions
    #[arg(short = 'j', long)]
    pub js: Option<String>,
    /// path to Python functions to expose to expressions (a subset of Python, run natively)
    #[arg(long)]
    pub py: Option<String>,
    /// language of the expressions given on the command line [default: py with --py alone, otherwise js]
    #[arg(long = "expr-lang", value_enum)]
    pub expr_lang: Option<crate::engine::Lang>,
    /// engine for JavaScript: the native one, QuickJS, or native with QuickJS for code it refuses
    #[arg(long = "js-engine", value_enum, default_value = "auto")]
    pub js_engine: crate::engine::JsEngine,
    /// pedigree file with family relations, sex, and affected status
    #[arg(short = 'p', long)]
    pub ped: Option<String>,
    /// path to file of group aliases
    #[arg(short = 'a', long)]
    pub alias: Option<String>,
    /// path to output VCF/BCF
    #[arg(short = 'o', long = "out-vcf", default_value = "/dev/stdout")]
    pub out_vcf: String,
    /// only output variants that pass at least one of the filters
    #[arg(long)]
    pub pass_only: bool,
    /// don't evaluate expressions unless at least 1 sample is variable at the variant
    #[arg(long)]
    pub skip_non_variable: bool,
    /// expression(s) applied to each trio where 'mom', 'dad', 'kid' labels are available
    #[arg(long, allow_hyphen_values = true)]
    pub trio: Vec<String>,
    /// expression(s) applied to each family where 'fam' is available
    #[arg(long, allow_hyphen_values = true)]
    pub family_expr: Vec<String>,
    /// expression(s) applied to the groups defined in the alias option
    #[arg(long, allow_hyphen_values = true)]
    pub group_expr: Vec<String>,
    /// expression(s) applied to each sample in the VCF
    #[arg(long, allow_hyphen_values = true)]
    pub sample_expr: Vec<String>,
    /// expression using only attributes from the INFO field or variant
    #[arg(long, allow_hyphen_values = true)]
    pub info: Option<String>,
    /// path(s) to compressed gnotate file(s)
    #[arg(short = 'g', long)]
    pub gnotate: Vec<String>,
}

/// Regions to skip (`--exclude`), keyed by chromosome without a `chr` prefix.
#[derive(Default, Debug)]
pub(crate) struct ExcludeRegions {
    /// Per chromosome: all interval starts, sorted, and all ends, sorted.
    by_chrom: std::collections::HashMap<String, (Vec<i64>, Vec<i64>)>,
}

fn strip_chr(name: &str) -> &str {
    if name.len() > 3 && name.starts_with("chr") { &name[3..] } else { name }
}

impl ExcludeRegions {
    /// Parse BED text: `chrom<TAB>start<TAB>end`, 0-based and half-open.
    /// `track` and `#` lines are skipped; a line with fewer than three
    /// columns is reported and skipped, as upstream does.
    pub(crate) fn parse(text: &str) -> Result<Self> {
        let mut out = ExcludeRegions::default();
        for line in text.lines() {
            if line.is_empty() || line.starts_with('#') || line.starts_with("track ") {
                continue;
            }
            let cols: Vec<&str> = line.trim().splitn(4, '\t').collect();
            if cols.len() < 3 {
                eprintln!("[slivar] skipping bad bed line:{}", line.trim());
                continue;
            }
            let start: i64 = cols[1].parse().with_context(|| format!("bad start in exclude BED line: {line}"))?;
            let end: i64 = cols[2].parse().with_context(|| format!("bad end in exclude BED line: {line}"))?;
            if start > end {
                bail!("exclude BED line has start after end: {line}");
            }
            let entry = out.by_chrom.entry(strip_chr(cols[0]).to_string()).or_default();
            entry.0.push(start);
            entry.1.push(end);
        }
        for (starts, ends) in out.by_chrom.values_mut() {
            starts.sort_unstable();
            ends.sort_unstable();
        }
        Ok(out)
    }

    /// True when any region overlaps the half-open interval [start, stop).
    pub(crate) fn overlaps(&self, chrom: &str, start: i64, stop: i64) -> bool {
        match self.by_chrom.get(strip_chr(chrom)) {
            // Intervals starting before `stop`, minus those ending at or
            // before `start`, is the number that overlap.
            Some((starts, ends)) => starts.partition_point(|&s| s < stop) > ends.partition_point(|&e| e <= start),
            None => false,
        }
    }
}

fn env_set(name: &str) -> bool {
    std::env::var(name).map(|v| !v.is_empty()).unwrap_or(false)
}

/// Read a text file that may be gzip or bgzip compressed.
pub(crate) fn read_maybe_gzipped(path: &str) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("couldn't open: {path}"))?;
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut text = String::new();
        flate2::read::MultiGzDecoder::new(&bytes[..]).read_to_string(&mut text).with_context(|| format!("couldn't decompress: {path}"))?;
        Ok(text)
    } else {
        String::from_utf8(bytes).with_context(|| format!("{path} is not text"))
    }
}

/// `--region` is a BED file when it names an existing file whose first data
/// line has numeric start and end columns; otherwise it is a region string
/// handed to htslib unchanged. BED rows become 1-based `chrom:start+1-end`.
fn regions_from_arg(arg: &str) -> Result<Vec<String>> {
    let looks_like_region = arg.contains('-') && arg.contains(':');
    if !looks_like_region && std::path::Path::new(arg).is_file() {
        let text = read_maybe_gzipped(arg)?;
        let data: Vec<&str> = text.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()).collect();
        let numeric = |t: &str| !t.is_empty() && t.bytes().all(|c| c.is_ascii_digit());
        let is_bed = data.first().is_some_and(|l| {
            let t: Vec<&str> = l.trim().split('\t').collect();
            t.len() >= 3 && numeric(t[1]) && numeric(t[2])
        });
        if is_bed {
            return data.iter().map(|line| bed_line_to_region(line).with_context(|| format!("bad BED line in {arg}: {line}"))).collect();
        }
        eprintln!("[slivar] tried '{arg}' as a region file but it did not have proper format. Trying as an actual region");
    }
    Ok(vec![arg.to_string()])
}

fn bed_line_to_region(line: &str) -> Result<String> {
    let t: Vec<&str> = line.trim().split('\t').collect();
    if t.len() < 3 {
        bail!("expected at least 3 tab-separated columns");
    }
    let start: u64 = t[1].parse().context("start is not a number")?;
    Ok(format!("{}:{}-{}", t[0], start + 1, t[2]))
}

/// Split `name:expression` pairs, reject duplicate names across all kinds.
fn named(expressions: &[String], seen: &mut Vec<String>) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for e in expressions {
        let Some((name, expr)) = e.split_once(':') else {
            bail!("must specify name:expression pairs. got:{e}");
        };
        if seen.iter().any(|s| s == name) {
            // Matches upstream's message, which callers may grep for.
            return Err(anyhow!("duplicate label '{name}'. Use unique labels"));
        }
        seen.push(name.to_string());
        out.push((name.to_string(), expr.to_string()));
    }
    Ok(out)
}

fn info_line(name: &str, expr: &str, vcf: &str) -> String {
    let clean = expr.replace(['"', '\''], "");
    format!("##INFO=<ID={name},Number=.,Type=String,Description=\"added by slivar with expression: '{clean}' from {vcf}\">")
}

/// Per-sample counts of passing variants for the final summary table.
struct Counter {
    samples: Vec<String>,
    exprs: Vec<String>,
    counts: Vec<Vec<u64>>,
}

impl Counter {
    fn new(samples: Vec<String>, exprs: Vec<String>) -> Self {
        let counts = vec![vec![0; exprs.len()]; samples.len()];
        Counter { samples, exprs, counts }
    }

    fn inc(&mut self, sample_ids: &[String], expr: &str) {
        let Some(j) = self.exprs.iter().position(|e| e == expr) else { return };
        for id in sample_ids {
            if let Some(i) = self.samples.iter().position(|s| s == id) {
                self.counts[i][j] += 1;
            }
        }
    }

    /// The table, limited to `only` when that list is not empty.
    fn table(&self, only: &[String]) -> String {
        let mut out = format!("sample\t{}", self.exprs.join("\t"));
        let mut rows = Vec::new();
        for (i, s) in self.samples.iter().enumerate() {
            if !only.is_empty() && !only.contains(s) {
                continue;
            }
            let mut line = s.clone();
            for c in &self.counts[i] {
                line.push('\t');
                line.push_str(&c.to_string());
            }
            rows.push(line);
        }
        out.push('\n');
        out.push_str(&rows.join("\n"));
        out.push('\n');
        out
    }
}

pub fn run(args: &ExprArgs) -> Result<()> {
    let exclude = match &args.exclude {
        Some(path) => Some(ExcludeRegions::parse(&read_maybe_gzipped(path)?)?),
        None => None,
    };
    let no_info = args.info.as_deref().is_none_or(str::is_empty);
    if args.ped.is_none() && args.alias.is_none() && no_info && args.gnotate.is_empty() {
        bail!("must specify either --ped or --alias");
    }
    let quiet = env_set("SLIVAR_QUIET");

    // "*" and "-3" mean every record, as in hts-nim.
    let regions = match args.region.as_deref() {
        Some(r) if !r.is_empty() && r != "nil" && r != "*" && r != "-3" => Some(regions_from_arg(r)?),
        _ => None,
    };
    let mut reader = VcfReader::open(&args.vcf)?;
    let vcf_samples = reader.samples();
    let samples = match &args.ped {
        Some(path) => {
            let matched = ped::match_to_vcf(ped::parse_ped(path)?, &vcf_samples);
            // Like upstream, restrict the VCF to the pedigree's samples: output
            // records carry only those columns (none when nothing matches).
            let ids: Vec<&str> = matched.iter().map(|s| s.id.as_str()).collect();
            reader.set_samples(&ids)?;
            matched
        }
        None => ped::from_vcf_samples(&vcf_samples),
    };
    if !quiet {
        eprintln!("[slivar] {} samples matched in VCF and PED to be evaluated", samples.len());
    }
    let sample_ids: Vec<String> = samples.iter().map(|s| s.id.clone()).collect();
    let groups = match &args.alias {
        Some(path) => groups::parse_groups(path, &sample_ids)?,
        None => Vec::new(),
    };

    let mut gnotaters = Vec::new();
    for path in &args.gnotate {
        gnotaters.push(Gnotater::open(path, quiet)?);
    }

    // Named expressions; their INFO header lines are added in upstream's order.
    let mut seen = Vec::new();
    let trio = named(&args.trio, &mut seen)?;
    let group = named(&args.group_expr, &mut seen)?;
    let sample = named(&args.sample_expr, &mut seen)?;
    if !args.family_expr.is_empty() && args.ped.is_none() {
        bail!("error must specify --ped to use with --family-expr");
    }
    let family = named(&args.family_expr, &mut seen)?;

    // New INFO fields are declared on the reader's header, as upstream does,
    // so records can carry them without being re-mapped to another header.
    let mut new_lines: Vec<String> = gnotaters.iter().flat_map(|g| g.header_lines()).collect();
    new_lines.extend(trio.iter().chain(&group).chain(&sample).chain(&family).map(|(name, expr)| info_line(name, expr, &args.vcf)));

    let mut descriptions: Vec<(String, String)> = Vec::new();
    let mut existing_info: Vec<String> = Vec::new();
    let mut existing_types: Vec<(String, String)> = Vec::new();
    for (id, ty, description) in reader.info_declarations() {
        existing_info.push(id.clone());
        existing_types.push((id.clone(), ty));
        descriptions.push((id, description));
    }
    for g in &gnotaters {
        g.check_header(&existing_types)?;
    }
    let gene_fields = evaluator::detect_gene_fields(&|f| descriptions.iter().find(|(id, _)| id == f).map(|(_, d)| d.clone()))?;
    if !gene_fields.is_empty() {
        for k in ["impactful", "genic"] {
            if existing_info.iter().any(|e| e == k) {
                eprintln!("[slivar] couldn't add '{k}' to header as it already existed");
                continue;
            }
            new_lines.push(format!(
                "##INFO=<ID={k},Number=0,Type=Flag,Description=\"variant is {k} according to slivar and impacts added by VEP/snpEff/bcftools (https://github.com/brentp/slivar/wiki/impactful)\">"
            ));
        }
        if !existing_info.iter().any(|e| e == "highest_impact_order") {
            new_lines.push("##INFO=<ID=highest_impact_order,Number=1,Type=Integer,Description=\"impact order (lower is higher) of this variant across all genes and transcripts it overlaps. this integer can be used as a look into the order list to get the actual impact\">".to_string());
        }
    }

    for line in &new_lines {
        reader.append_header_line(line)?;
    }
    reader.sync()?;
    let mut writer = VcfWriter::create(&args.out_vcf, &reader)?;

    let impact_order = match std::env::var("SLIVAR_IMPACTFUL_ORDER") {
        Ok(path) if !path.is_empty() => {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("[slivar] couldn't open file at:{path} specified by env var 'SLIVAR_IMPACTFUL_ORDER'"))?;
            impact::parse_order(&text)
        }
        _ => impact::default_order(),
    };
    let strict = !env_set("SLIVAR_NO_ATTRIBUTE_CHECKING");
    if !strict && !quiet {
        eprintln!("[slivar] using non-strict mode. missing attributes will not show a warning or error");
    }
    let lang = args.expr_lang.unwrap_or(if args.py.is_some() && args.js.is_none() { crate::engine::Lang::Py } else { crate::engine::Lang::Js });
    let js_code = match &args.js {
        Some(path) => Some(std::fs::read_to_string(path).with_context(|| format!("couldn't open functions file: {path}"))?),
        None => None,
    };
    let quickjs = match args.js_engine {
        crate::engine::JsEngine::Native => false,
        crate::engine::JsEngine::Quickjs => true,
        // Only JavaScript can fall back; a run that uses Python stays native.
        crate::engine::JsEngine::Auto if args.py.is_some() || lang == crate::engine::Lang::Py => false,
        crate::engine::JsEngine::Auto => {
            let mut sources: Vec<&str> = trio.iter().chain(&group).chain(&sample).chain(&family).map(|(_, e)| e.as_str()).collect();
            sources.extend(args.info.as_deref().filter(|i| !i.is_empty() && *i != "nil"));
            match crate::engine::native_refusal(&sources, js_code.as_deref()) {
                Some(reason) => {
                    eprintln!("[slivar-rs] using the QuickJS engine, which is slower: the native engine refused this JavaScript ({reason})");
                    true
                }
                None => false,
            }
        }
    };
    if quickjs && (args.py.is_some() || lang == crate::engine::Lang::Py) {
        bail!("--js-engine quickjs cannot be combined with Python (--py, --expr-lang py)");
    }
    let config = Config {
        skip_non_variable: args.skip_non_variable,
        allow_fmt_strings: env_set("SLIVAR_FORMAT_STRINGS"),
        strict,
        impact_order,
        quickjs,
    };
    let mut ev = Evaluator::new(samples, groups, gene_fields, config)?;
    ev.lang = lang;
    ev.gnotaters = gnotaters;

    let compile_all = |ev: &mut Evaluator, list: &[(String, String)]| -> Result<Vec<NamedExpr>> {
        list.iter().map(|(name, expr)| Ok(NamedExpr { name: name.clone(), program: ev.compile(expr)? })).collect()
    };
    ev.trio_exprs = compile_all(&mut ev, &trio)?;
    ev.group_exprs = compile_all(&mut ev, &group)?;
    let sample_exprs = compile_all(&mut ev, &sample)?;
    ev.group_exprs.extend(sample_exprs);
    ev.family_exprs = compile_all(&mut ev, &family)?;
    if !sample.is_empty() {
        ev.add_sample_group();
    }
    if let Some(info) = args.info.as_deref() {
        if !info.is_empty() && info != "nil" {
            ev.set_info_expr(info)?;
        }
    }
    if !trio.is_empty() {
        if ev.n_trios() > 0 {
            if !quiet {
                eprintln!("[slivar] evaluating on {} trios", ev.n_trios());
            }
        } else {
            eprintln!("[slivar] WARNING! specified --trio expressions without any trios");
        }
    }

    // With only trio expressions, the summary lists the trio kids only.
    let out_samples = if !trio.is_empty() && group.is_empty() && sample.is_empty() && family.is_empty() { ev.trio_kid_ids() } else { Vec::new() };
    let expr_names: Vec<String> = ev.trio_exprs.iter().chain(&ev.group_exprs).chain(&ev.family_exprs).map(|e| e.name.clone()).collect();
    let mut counter = Counter::new(ev.samples().iter().map(|s| s.id.clone()).collect(), expr_names);

    // An INFO-only run has nothing to annotate, so it filters.
    let pass_only = args.pass_only || (ev.has_info_expr() && !ev.has_sample_expressions());

    if let Some(code) = &js_code {
        ev.load_functions(code, crate::engine::Lang::Js)?;
    }
    if let Some(path) = &args.py {
        let code = std::fs::read_to_string(path).with_context(|| format!("couldn't open functions file: {path}"))?;
        ev.load_functions(&code, crate::engine::Lang::Py).with_context(|| format!("in {path}"))?;
    }

    let no_report_all = env_set("SLIVAR_NO_REPORT_ALL");
    let (mut evaluated, mut written, mut nerrors) = (0u64, 0u64, 0usize);
    let mut rec = reader.empty_record();
    let passes: Vec<Option<String>> = match regions {
        Some(list) => list.into_iter().map(Some).collect(),
        None => vec![None],
    };
    for region in passes {
        if let Some(region) = &region {
            reader.query(region)?;
        }
        while reader.read(&mut rec)? {
            if let Some(exclude) = &exclude {
                // Excluded variants are never written and never counted.
                let chrom = rec.rid().and_then(|rid| rec.header().rid2name(rid).ok()).map(|c| String::from_utf8_lossy(c).into_owned()).unwrap_or_default();
                if exclude.overlaps(&chrom, rec.pos(), rec.pos() + rec.rlen()) {
                    continue;
                }
            }
            evaluated += 1;
            let mut any_pass = 0i64;
            for r in ev.evaluate(&mut rec, &mut nerrors)? {
                if pass_only && r.samples.is_empty() && !r.name.is_empty() {
                    continue;
                }
                any_pass += 1;
                if !r.name.is_empty() {
                    if !r.family_only || !no_report_all {
                        let joined = r.samples.join(",");
                        rec.push_info_string(r.name.as_bytes(), &[joined.as_bytes()]).with_context(|| format!("error setting field:{}", r.name))?;
                    } else {
                        any_pass -= 1;
                    }
                    if !r.family_only {
                        counter.inc(&r.samples, &r.name);
                    }
                }
            }
            if evaluated >= 1000 && nerrors as f64 / evaluated as f64 > 0.2 {
                bail!("too many errors {nerrors} out of {evaluated}. please check your expression");
            }
            if any_pass > 0 || !pass_only {
                writer.write(&mut reader, &mut rec)?;
                written += 1;
            }
        }
    }
    if !quiet {
        eprintln!("[slivar] Finished. evaluated {evaluated} total variants and wrote {written} variants that passed your slivar expressions.");
    }
    writer.finish()?;

    if ev.has_sample_expressions() {
        let table = counter.table(&out_samples);
        match std::env::var("SLIVAR_SUMMARY_FILE") {
            Ok(path) if !path.is_empty() => {
                std::fs::write(&path, table).with_context(|| format!("[slivar] couldn't open summary file:{path}"))?;
                if !quiet {
                    eprintln!("[slivar] wrote summary table to:{path}");
                }
            }
            _ => eprintln!("{table}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclude_regions_are_half_open_and_ignore_chr_prefix() {
        let ex = ExcludeRegions::parse("track name=x\n#comment\nchr1\t100\t200\tname\n1\t500\t501\nbad line\n2\t0\t10\n").unwrap();
        // A SNV at 0-based position p covers [p, p + 1).
        assert!(!ex.overlaps("1", 99, 100));
        assert!(ex.overlaps("1", 100, 101));
        assert!(ex.overlaps("chr1", 199, 200));
        assert!(!ex.overlaps("1", 200, 201));
        assert!(ex.overlaps("1", 500, 501));
        // A deletion reaching into a region overlaps it.
        assert!(ex.overlaps("1", 90, 101));
        assert!(!ex.overlaps("3", 100, 101));
        assert!(ex.overlaps("chr2", 5, 6));
        assert!(ExcludeRegions::parse("1\tx\t5\n").is_err());
        assert!(ExcludeRegions::parse("1\t1000\t100\n").is_err(), "start after end is rejected");
        // Blank lines are skipped; regions after them still count.
        let ex = ExcludeRegions::parse("1\t10\t20\n\n1\t30\t40\n").unwrap();
        assert!(ex.overlaps("1", 35, 36));
    }

    #[test]
    fn bed_rows_become_one_based_regions() {
        assert_eq!(bed_line_to_region("chr1\t99\t200\tname").unwrap(), "chr1:100-200");
        assert!(bed_line_to_region("chr1\t99").is_err());
        assert!(bed_line_to_region("chr1\tx\t200").is_err());
    }

    #[test]
    fn named_expressions_split_on_first_colon_and_reject_duplicates() {
        let mut seen = Vec::new();
        let a = named(&["dn:kid.het ? a : b".to_string()], &mut seen).unwrap();
        assert_eq!(a[0], ("dn".to_string(), "kid.het ? a : b".to_string()));
        assert!(named(&["dn:x".to_string()], &mut seen).unwrap_err().to_string().contains("duplicate label"));
        assert!(named(&["no_colon".to_string()], &mut seen).is_err());
    }

    #[test]
    fn info_header_line_strips_quotes_from_the_expression() {
        let line = info_line("x", "variant.FILTER == 'PASS' && \"a\" in INFO", "in.vcf");
        assert!(line.contains("expression: 'variant.FILTER == PASS && a in INFO' from in.vcf"));
    }

    #[test]
    fn counter_table_matches_upstream_layout() {
        let mut c = Counter::new(vec!["a".into(), "b".into()], vec!["x".into(), "y".into()]);
        c.inc(&["a".to_string()], "x");
        c.inc(&["a".to_string(), "b".to_string()], "y");
        assert_eq!(c.table(&[]), "sample\tx\ty\na\t1\t1\nb\t0\t1\n");
        assert_eq!(c.table(&["b".to_string()]), "sample\tx\ty\nb\t0\t1\n");
    }
}
