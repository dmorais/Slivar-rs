//! The `expr` subcommand: filter and annotate variants with expressions.

use crate::evaluator::{self, Config, Evaluator, NamedExpr};
use crate::{groups, impact, ped};
use anyhow::{anyhow, bail, Context, Result};
use clap::Args;
use rust_htslib::bcf::header::HeaderRecord;
use rust_htslib::bcf::{self, Read};
use rust_htslib::htslib;
use std::ffi::CString;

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
    #[arg(long)]
    pub trio: Vec<String>,
    /// expression(s) applied to each family where 'fam' is available
    #[arg(long)]
    pub family_expr: Vec<String>,
    /// expression(s) applied to the groups defined in the alias option
    #[arg(long)]
    pub group_expr: Vec<String>,
    /// expression(s) applied to each sample in the VCF
    #[arg(long)]
    pub sample_expr: Vec<String>,
    /// expression using only attributes from the INFO field or variant
    #[arg(long)]
    pub info: Option<String>,
    /// path(s) to compressed gnotate file(s)
    #[arg(short = 'g', long)]
    pub gnotate: Vec<String>,
}

impl ExprArgs {
    /// Options accepted on the command line but not implemented yet. Failing
    /// here is deliberate: silently ignoring a filter or an annotation source
    /// would write output that looks valid and is not.
    fn unimplemented_options(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.exclude.is_some() {
            v.push("--exclude");
        }
        if !self.gnotate.is_empty() {
            v.push("--gnotate");
        }
        v
    }
}

fn env_set(name: &str) -> bool {
    std::env::var(name).map(|v| !v.is_empty()).unwrap_or(false)
}

/// Output format follows the file extension, as htslib does for upstream slivar.
fn output_format(path: &str) -> (bool, bcf::Format) {
    if path.ends_with(".bcf") {
        (false, bcf::Format::Bcf)
    } else if path.ends_with(".gz") || path.ends_with(".bgz") {
        (false, bcf::Format::Vcf)
    } else {
        (true, bcf::Format::Vcf)
    }
}

/// Plain sequential reading, or indexed reading when `--region` is given.
enum AnyReader {
    Plain(bcf::Reader),
    Indexed(bcf::IndexedReader),
}

impl AnyReader {
    fn header(&self) -> &bcf::header::HeaderView {
        match self {
            AnyReader::Plain(r) => r.header(),
            AnyReader::Indexed(r) => r.header(),
        }
    }

    fn read(&mut self, rec: &mut bcf::Record) -> Option<rust_htslib::errors::Result<()>> {
        match self {
            AnyReader::Plain(r) => r.read(rec),
            AnyReader::Indexed(r) => r.read(rec),
        }
    }

    fn empty_record(&self) -> bcf::Record {
        match self {
            AnyReader::Plain(r) => r.empty_record(),
            AnyReader::Indexed(r) => r.empty_record(),
        }
    }
}

/// A region as (contig, 0-based inclusive start, optional 0-based inclusive end).
type Region = (String, u64, Option<u64>);

/// Parse `chr`, `chr:start`, or `chr:start-end` (1-based, inclusive, commas allowed).
fn parse_region(text: &str) -> Result<Region> {
    let Some((chrom, range)) = text.rsplit_once(':') else {
        return Ok((text.to_string(), 0, None));
    };
    let range = range.replace(',', "");
    let (start, end) = match range.split_once('-') {
        Some((s, e)) => (s.to_string(), Some(e.to_string())),
        None => (range, None),
    };
    let start: u64 = start.parse().with_context(|| format!("bad region start in '{text}'"))?;
    let end = match end {
        Some(e) => Some(e.parse::<u64>().with_context(|| format!("bad region end in '{text}'"))?),
        None => None,
    };
    Ok((chrom.to_string(), start.saturating_sub(1), end.map(|e| e.saturating_sub(1))))
}

/// `--region` is a BED file when it names an existing file whose first data
/// line has numeric start and end columns; otherwise it is a region string.
fn regions_from_arg(arg: &str) -> Result<Vec<Region>> {
    let looks_like_region = arg.contains('-') && arg.contains(':');
    if !looks_like_region && std::path::Path::new(arg).is_file() {
        let text = std::fs::read_to_string(arg).with_context(|| format!("couldn't open region file: {arg}"))?;
        let data: Vec<&str> = text.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()).collect();
        let is_bed = data.first().is_some_and(|l| {
            let t: Vec<&str> = l.trim().split('\t').collect();
            t.len() >= 3 && t[1].bytes().all(|c| c.is_ascii_digit()) && t[2].bytes().all(|c| c.is_ascii_digit())
        });
        if is_bed {
            let mut out = Vec::new();
            for line in data {
                let t: Vec<&str> = line.trim().split('\t').collect();
                if t.len() < 3 {
                    bail!("bad BED line in {arg}: {line}");
                }
                let start: u64 = t[1].parse().with_context(|| format!("bad BED start: {line}"))?;
                let end: u64 = t[2].parse().with_context(|| format!("bad BED end: {line}"))?;
                // BED is 0-based half-open: [start, end) is [start, end - 1] inclusive.
                out.push((t[0].to_string(), start, Some(end.saturating_sub(1))));
            }
            return Ok(out);
        }
        eprintln!("[slivar] tried '{arg}' as a region file but it did not have proper format. Trying as an actual region");
    }
    Ok(vec![parse_region(arg)?])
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
    let todo = args.unimplemented_options();
    if !todo.is_empty() {
        bail!("not implemented yet in slivar-rs: {}", todo.join(", "));
    }
    if args.ped.is_none() && args.alias.is_none() && args.info.is_none() && args.gnotate.is_empty() {
        bail!("must specify either --ped or --alias");
    }
    let quiet = env_set("SLIVAR_QUIET");

    let regions = match args.region.as_deref() {
        Some(r) if !r.is_empty() && r != "nil" => Some(regions_from_arg(r)?),
        _ => None,
    };
    let mut reader = if regions.is_some() {
        AnyReader::Indexed(bcf::IndexedReader::from_path(&args.vcf).with_context(|| format!("couldn't open:{} (an index is needed for --region)", args.vcf))?)
    } else {
        AnyReader::Plain(bcf::Reader::from_path(&args.vcf).with_context(|| format!("couldn't open:{}", args.vcf))?)
    };
    match &mut reader {
        AnyReader::Plain(r) => r.set_threads(2)?,
        AnyReader::Indexed(r) => r.set_threads(2)?,
    }

    // A sites-only VCF has no sample array at all; asking htslib for it is invalid.
    let vcf_samples: Vec<String> = if reader.header().sample_count() == 0 {
        Vec::new()
    } else {
        reader.header().samples().iter().map(|s| String::from_utf8_lossy(s).into_owned()).collect()
    };
    let samples = match &args.ped {
        Some(path) => {
            let matched = ped::match_to_vcf(ped::parse_ped(path)?, &vcf_samples);
            // Like upstream, restrict the VCF to the pedigree's samples: output
            // records carry only those columns.
            let list = matched.iter().map(|s| s.id.as_str()).collect::<Vec<_>>().join(",");
            let list = CString::new(if list.is_empty() { "-".to_string() } else { list })?;
            // SAFETY: the header pointer is valid while `reader` lives, and no
            // record has been read yet, so no record holds the old layout.
            let ret = unsafe { htslib::bcf_hdr_set_samples(reader.header().as_ptr(), list.as_ptr(), 0) };
            if ret != 0 {
                bail!("couldn't restrict {} to the samples in {path}", args.vcf);
            }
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

    // Named expressions; their INFO header lines are added in upstream's order.
    let mut seen = Vec::new();
    let trio = named(&args.trio, &mut seen)?;
    let group = named(&args.group_expr, &mut seen)?;
    let sample = named(&args.sample_expr, &mut seen)?;
    if !args.family_expr.is_empty() && args.ped.is_none() {
        bail!("error must specify --ped to use with --family-expr");
    }
    let family = named(&args.family_expr, &mut seen)?;

    let mut header = bcf::Header::from_template(reader.header());
    for (name, expr) in trio.iter().chain(&group).chain(&sample).chain(&family) {
        header.push_record(info_line(name, expr, &args.vcf).as_bytes());
    }

    let mut descriptions: Vec<(String, String)> = Vec::new();
    let mut existing_info: Vec<String> = Vec::new();
    for rec in reader.header().header_records() {
        if let HeaderRecord::Info { values, .. } = rec {
            if let Some(id) = values.get("ID") {
                existing_info.push(id.clone());
                if let Some(d) = values.get("Description") {
                    descriptions.push((id.clone(), d.trim_matches('"').to_string()));
                }
            }
        }
    }
    let gene_fields = evaluator::detect_gene_fields(&|f| descriptions.iter().find(|(id, _)| id == f).map(|(_, d)| d.clone()))?;
    if !gene_fields.is_empty() {
        for k in ["impactful", "genic"] {
            if existing_info.iter().any(|e| e == k) {
                eprintln!("[slivar] couldn't add '{k}' to header as it already existed");
                continue;
            }
            header.push_record(
                format!("##INFO=<ID={k},Number=0,Type=Flag,Description=\"variant is {k} according to slivar and impacts added by VEP/snpEff/bcftools (https://github.com/brentp/slivar/wiki/impactful)\">").as_bytes(),
            );
        }
        if !existing_info.iter().any(|e| e == "highest_impact_order") {
            header.push_record(b"##INFO=<ID=highest_impact_order,Number=1,Type=Integer,Description=\"impact order (lower is higher) of this variant across all genes and transcripts it overlaps. this integer can be used as a look into the order list to get the actual impact\">");
        }
    }

    let (uncompressed, format) = output_format(&args.out_vcf);
    let mut writer = bcf::Writer::from_path(&args.out_vcf, &header, uncompressed, format).with_context(|| format!("couldn't open:{}", args.out_vcf))?;
    writer.set_threads(2)?;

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
    let config = Config {
        skip_non_variable: args.skip_non_variable,
        allow_fmt_strings: env_set("SLIVAR_FORMAT_STRINGS"),
        strict,
        impact_order,
    };
    let mut ev = Evaluator::new(writer.header(), samples, groups, gene_fields, config)?;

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

    if let Some(path) = &args.js {
        let code = std::fs::read_to_string(path).with_context(|| format!("couldn't open functions file: {path}"))?;
        ev.load_functions(&code)?;
    }

    let no_report_all = env_set("SLIVAR_NO_REPORT_ALL");
    let (mut evaluated, mut written, mut nerrors) = (0u64, 0u64, 0usize);
    let mut rec = reader.empty_record();
    let passes: Vec<Option<Region>> = match regions {
        Some(list) => list.into_iter().map(Some).collect(),
        None => vec![None],
    };
    for region in passes {
        if let (Some((chrom, start, end)), AnyReader::Indexed(r)) = (&region, &mut reader) {
            let Ok(rid) = r.header().name2rid(chrom.as_bytes()) else {
                eprintln!("[slivar] region contig '{chrom}' not found in {}", args.vcf);
                continue;
            };
            r.fetch(rid, *start, *end)?;
        }
        while let Some(result) = reader.read(&mut rec) {
            result.context("error reading variant")?;
            evaluated += 1;
            // Attach the output header so new INFO fields can be written.
            writer.translate(&mut rec);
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
                writer.write(&rec).context("error writing variant")?;
                written += 1;
            }
        }
    }
    if !quiet {
        eprintln!("[slivar] Finished. evaluated {evaluated} total variants and wrote {written} variants that passed your slivar expressions.");
    }
    drop(writer);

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
    fn format_follows_extension() {
        assert!(matches!(output_format("x.bcf"), (false, bcf::Format::Bcf)));
        assert!(matches!(output_format("x.vcf.gz"), (false, bcf::Format::Vcf)));
        assert!(matches!(output_format("/dev/stdout"), (true, bcf::Format::Vcf)));
    }

    #[test]
    fn regions_are_converted_to_zero_based_inclusive() {
        assert_eq!(parse_region("chr1").unwrap(), ("chr1".to_string(), 0, None));
        assert_eq!(parse_region("1:222-333").unwrap(), ("1".to_string(), 221, Some(332)));
        assert_eq!(parse_region("1:1,000-2,000").unwrap(), ("1".to_string(), 999, Some(1999)));
        assert_eq!(parse_region("1:500").unwrap(), ("1".to_string(), 499, None));
        assert!(parse_region("1:a-b").is_err());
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
