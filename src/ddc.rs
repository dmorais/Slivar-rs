//! `ddc` (data-driven cutoffs): collect, for up to four trios, the quality
//! values of variants that are inherited or that violate Mendelian
//! inheritance, and write an interactive HTML page to explore cutoffs.

use crate::evaluator::{filter_names, record_gt_class_upstream};
use crate::nimtable::iteration_order;
use crate::ped::{self, Sample};
use crate::vcfio::{FormatBuffer, VcfReader};
use anyhow::{bail, Context, Result};
use clap::Args;
use rust_htslib::bcf::Record;
use std::collections::HashMap;

/// The page, from upstream slivar (MIT, see LICENSE-upstream-slivar).
const TEMPLATE: &str = include_str!("ddc.html");
const MAX_TRIOS: usize = 4;

#[derive(Args, Debug)]
pub struct DdcArgs {
    /// limit to this chromosome only. use '-3' for all chromosomes (in the case of exome data)
    #[arg(long, default_value = "chr15", allow_hyphen_values = true)]
    pub chrom: String,
    /// comma-delimited list of info fields
    #[arg(long = "info-fields", default_value = "")]
    pub info_fields: String,
    /// comma-delimited list of sample fields
    #[arg(long = "fmt-fields", default_value = "")]
    pub fmt_fields: String,
    /// path to output file
    #[arg(long, default_value = "slivar-ddc.html")]
    pub html: String,
    pub vcf: String,
    pub ped: String,
}

/// A number as the page's script expects it: three decimals, trailing zeros
/// removed. Upstream prints `nan` and `inf`, which are not JavaScript.
fn number(v: f32) -> String {
    if v.is_nan() {
        return "NaN".to_string();
    }
    if v.is_infinite() {
        return if v > 0.0 { "Infinity".to_string() } else { "-Infinity".to_string() };
    }
    let text = format!("{:.3}", f64::from(v));
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() { "0".to_string() } else { text.to_string() }
}

fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_list<T>(items: &[T], show: impl Fn(&T) -> String) -> String {
    format!("[{}]", items.iter().map(show).collect::<Vec<_>>().join(","))
}

/// Named columns of numbers. Written in the order of upstream's hash table.
#[derive(Default)]
struct Columns<T> {
    names: Vec<String>,
    values: Vec<Vec<T>>,
}

impl<T> Columns<T> {
    fn add(&mut self, name: &str) {
        if !self.names.iter().any(|n| n == name) {
            self.names.push(name.to_string());
            self.values.push(Vec::new());
        }
    }

    fn order(&self) -> Vec<usize> {
        iteration_order(&self.names)
    }
}

fn float_columns_json(c: &Columns<f32>) -> String {
    if c.names.is_empty() {
        eprintln!("[slivar ddc] no values found");
        return "{}".to_string();
    }
    let parts: Vec<String> = c.order().into_iter().map(|i| format!("{}:{}", c.names[i], json_list(&c.values[i], |&v| number(v)))).collect();
    format!("{{{}\n}}", parts.join(",\n"))
}

struct Trio {
    sample_id: String,
    kid: usize,
    dad: usize,
    mom: usize,
    columns: Columns<f32>,
    variant_idxs: Vec<u32>,
    violations: Vec<bool>,
}

#[derive(Default)]
struct VariantInfo {
    floats: Columns<f32>,
    flags: Columns<bool>,
    variant_lengths: Vec<i64>,
    filters: Vec<String>,
    violations: Vec<bool>,
}

fn bools(v: &[bool]) -> String {
    json_list(v, |b| b.to_string())
}

fn trio_json(t: &Trio) -> String {
    format!(
        "{{sample_id: {},\ntbl: {},\nviolations: {},\nvariant_idxs: {}\n}}",
        json_string(&t.sample_id),
        float_columns_json(&t.columns),
        bools(&t.violations),
        json_list(&t.variant_idxs, |i| i.to_string())
    )
}

fn info_json(v: &VariantInfo) -> String {
    let flags: Vec<String> = v.flags.order().into_iter().map(|i| format!("{}:{}", json_string(&v.flags.names[i]), bools(&v.flags.values[i]))).collect();
    format!(
        "{{float_tbl: {},\nbool_tbl: {{{}}},\nvariant_lengths: {},\nfilters: {},\nviolations: {}\n}}",
        float_columns_json(&v.floats),
        flags.join(","),
        json_list(&v.variant_lengths, |i| i.to_string()),
        json_list(&v.filters, |f| json_string(f)),
        bools(&v.violations)
    )
}

/// htslib marks a missing integer with i32::MIN and a short vector's end with i32::MIN + 1.
fn present(v: i32) -> bool {
    v > i32::MIN + 1
}

/// Allele balance per sample: the AB field when the record has one, else
/// first-ALT reads over REF plus first-ALT reads from AD. Clamped to 0..1;
/// 0 where AD is missing.
fn allele_balance(rec: &Record, buffer: &mut FormatBuffer, n_samples: usize) -> Vec<f32> {
    let mut ab = match buffer.floats(rec, "AB") {
        Some(v) => v,
        None => {
            let Some(ad) = buffer.integers(rec, "AD") else { return Vec::new() };
            if n_samples == 0 || ad.is_empty() || !ad.len().is_multiple_of(n_samples) {
                return Vec::new();
            }
            // A missing count is no reads: `.` gives 0, and `.,5` gives 1.
            let reads = |v: Option<&i32>| v.copied().filter(|&x| present(x)).map_or(0, i64::from);
            ad.chunks(ad.len() / n_samples)
                .map(|s| {
                    let (r, a) = (reads(s.first()), reads(s.get(1)));
                    a as f32 / (r + a).max(1) as f32
                })
                .collect()
        }
    };
    // A missing AB (NaN) stays as it is.
    for v in &mut ab {
        *v = v.clamp(0.0, 1.0);
    }
    ab
}

/// One FORMAT field as a number per sample. An Integer field absent from the
/// record is derived from PL when it can be (GQ as the gap between the two
/// most likely genotypes).
fn sample_values(rec: &Record, field: &str, ty: Option<&str>, buffer: &mut FormatBuffer, n_samples: usize) -> Vec<f32> {
    if field == "AB" {
        return allele_balance(rec, buffer, n_samples);
    }
    match ty {
        Some("Float") => buffer.floats(rec, field).unwrap_or_default(),
        Some("Integer") => {
            if let Some(v) = buffer.integers(rec, field) {
                return v.iter().map(|&x| x as f32).collect();
            }
            let Some(pl) = buffer.integers(rec, "PL") else { return Vec::new() };
            if n_samples == 0 || !pl.len().is_multiple_of(n_samples) || pl.len() < 3 * n_samples {
                return Vec::new();
            }
            pl.chunks(pl.len() / n_samples)
                .map(|s| {
                    let mut likelihoods: Vec<i32> = s.iter().copied().filter(|&v| present(v)).collect();
                    likelihoods.sort_unstable();
                    match likelihoods.as_slice() {
                        [best, second, ..] => second.wrapping_sub(*best) as f32,
                        _ => i32::MIN as f32,
                    }
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Raised when a parent called homozygous reference has reads for the
/// alternate allele: the site is not used for that trio.
struct ParentHasAltReads;

fn parents(alts: &[i8], t: &Trio) -> [i8; 2] {
    [alts[t.mom], alts[t.dad]]
}

/// A genotype combination the parents cannot have produced.
fn violation(t: &Trio, alts: &[i8], ab: &[f32]) -> std::result::Result<bool, ParentHasAltReads> {
    let p = parents(alts, t);
    let kid = alts[t.kid];
    let result = (kid >= 1 && p == [0, 0]) || (kid == 2 && (p == [0, 1] || p == [1, 0])) || (kid == 0 && (p == [2, 1] || p == [1, 2]));
    if result && !ab.is_empty() && (ab[t.mom] > 0.0 || ab[t.dad] > 0.0) {
        return Err(ParentHasAltReads);
    }
    Ok(result)
}

/// A het kid with exactly one het parent and one homozygous-reference parent.
fn inherited(t: &Trio, alts: &[i8], ab: &[f32]) -> std::result::Result<bool, ParentHasAltReads> {
    let p = parents(alts, t);
    let result = alts[t.kid] == 1 && (p == [0, 1] || p == [1, 0]);
    if result && !ab.is_empty() && ((alts[t.dad] == 0 && ab[t.dad] > 0.0) || (alts[t.mom] == 0 && ab[t.mom] > 0.0)) {
        return Err(ParentHasAltReads);
    }
    Ok(result)
}

/// ALT length minus REF length; for symbolic alleles SVLEN, or the span
/// (negative for deletions).
fn variant_length(rec: &Record) -> i64 {
    let alleles = rec.alleles();
    let Some(alt) = alleles.get(1) else { return 0 };
    if alt.first() != Some(&b'<') {
        return alt.len() as i64 - alleles[0].len() as i64;
    }
    if let Ok(Some(v)) = rec.info(b"SVLEN").integer() {
        if let Some(&len) = v.first() {
            return i64::from(len);
        }
    }
    let span = rec.rlen() - 1;
    match crate::evaluator::info_string(rec, "SVTYPE").as_deref() {
        Some("DEL") => -span,
        _ => span,
    }
}

/// One INFO value (or QUAL) as a number; 0 when the record lacks it.
fn info_value(rec: &Record, field: &str, ty: Option<&str>) -> Result<f32> {
    if field == "QUAL" {
        return Ok(rec.qual());
    }
    let single = |n: usize| -> Result<()> {
        if n != 1 {
            bail!("[slivar] require only fields with single values got {n} in field {field}");
        }
        Ok(())
    };
    match ty {
        Some("Float") => match rec.info(field.as_bytes()).float() {
            Ok(Some(v)) => {
                single(v.len())?;
                Ok(v[0])
            }
            _ => Ok(0.0),
        },
        Some("Integer") => match rec.info(field.as_bytes()).integer() {
            Ok(Some(v)) => {
                single(v.len())?;
                Ok(v[0] as f32)
            }
            _ => Ok(0.0),
        },
        _ => Ok(0.0),
    }
}

fn split_fields(arg: &str) -> Vec<String> {
    arg.trim().split(',').map(String::from).collect()
}

/// The smaller of two values, ignoring a missing one (NaN), as C's `fmin`
/// and upstream do.
fn min_present(a: f32, b: f32) -> f32 {
    if a.is_nan() {
        b
    } else if b.is_nan() || a <= b {
        a
    } else {
        b
    }
}

pub fn run(args: &DdcArgs) -> Result<()> {
    let mut reader = VcfReader::open(&args.vcf).map_err(|_| anyhow::anyhow!("could not open vcf:{}", args.vcf))?;
    let samples: Vec<Sample> = ped::match_to_vcf(ped::parse_ped(&args.ped)?, &reader.samples());
    let ids: Vec<&str> = samples.iter().map(|s| s.id.as_str()).collect();
    reader.set_samples(&ids)?;
    let n_samples = samples.len();

    let mut kids = ped::trio_kids(&samples);
    if kids.len() > MAX_TRIOS {
        // Upstream draws four at random; the first four keep runs reproducible.
        eprintln!("[slivar] using the first {MAX_TRIOS} of {} trios", kids.len());
        kids.truncate(MAX_TRIOS);
    }
    let mut trios: Vec<Trio> = kids
        .iter()
        .map(|&k| Trio {
            sample_id: samples[k].id.clone(),
            kid: k,
            dad: samples[k].dad.expect("trio kid has a dad"),
            mom: samples[k].mom.expect("trio kid has a mom"),
            columns: Columns::default(),
            variant_idxs: Vec::new(),
            violations: Vec::new(),
        })
        .collect();

    let info_types: HashMap<String, String> = reader.info_declarations().into_iter().map(|(id, ty, _)| (id, ty)).collect();
    let fmt_types: HashMap<String, String> = reader.format_declarations().into_iter().collect();

    let mut infos = VariantInfo::default();
    if !args.info_fields.is_empty() {
        for f in split_fields(&args.info_fields) {
            match info_types.get(&f).map(String::as_str) {
                Some("Float" | "Integer") => infos.floats.add(&f),
                Some("Flag") => infos.flags.add(&f),
                Some(other) => {
                    use std::io::Write;
                    // A closed stdout must not stop the run.
                    let _ = writeln!(std::io::stdout(), "unknown type for:{f} {other}");
                }
                None if f == "QUAL" => infos.floats.add(&f),
                None => bail!("requested info field {f} not found in header"),
            }
        }
    }
    let fmt_fields = split_fields(&args.fmt_fields);
    for f in &fmt_fields {
        match fmt_types.get(f).map(String::as_str) {
            Some("Float" | "Integer") => {}
            Some(other) => bail!("only float and integer types for supported for format fields. got:{f} ({other})"),
            None if f == "AB" => {}
            None => bail!("requested info field {f} not found in header"),
        }
        for t in &mut trios {
            t.columns.add(f);
        }
    }
    let ab_field = fmt_fields.iter().position(|f| f == "AB");

    let skip_xy = matches!(args.chrom.as_str(), "*" | "-3");
    if !skip_xy {
        reader.query(&args.chrom)?;
    }

    let mut buffer = FormatBuffer::default();
    let mut rec = reader.empty_record();
    let mut variant_idx: u32 = 0;
    while reader.read(&mut rec)? {
        if skip_xy {
            let chrom = rec.rid().and_then(|r| rec.header().rid2name(r).ok()).unwrap_or_default();
            if matches!(chrom.last(), Some(b'X' | b'Y')) {
                continue;
            }
        }
        let fmts: Vec<Vec<f32>> = fmt_fields.iter().map(|f| sample_values(&rec, f, fmt_types.get(f).map(String::as_str), &mut buffer, n_samples)).collect();
        let ab: &[f32] = match ab_field {
            Some(i) if fmts[i].len() == n_samples => &fmts[i],
            _ => &[],
        };
        let alts = record_gt_class_upstream(&rec, &mut buffer);
        if alts.len() != n_samples {
            continue;
        }
        let (mut any_used, mut any_violation) = (false, false);
        for t in &mut trios {
            let (Ok(vio), Ok(inh)) = (violation(t, &alts, ab), inherited(t, &alts, ab)) else { continue };
            if !(vio || inh) {
                continue;
            }
            any_used = true;
            any_violation |= vio;
            t.variant_idxs.push(variant_idx);
            t.violations.push(vio);
            for (ci, name) in t.columns.names.iter().enumerate() {
                let fi = fmt_fields.iter().position(|f| f == name).expect("column comes from the field list");
                let fmt = &fmts[fi];
                if fmt.len() < n_samples {
                    continue;
                }
                // For GQ the weakest of the three genotypes counts.
                let value = if name == "GQ" { min_present(min_present(fmt[t.kid], fmt[t.dad]), fmt[t.mom]) } else { fmt[t.kid] };
                t.columns.values[ci].push(value);
            }
        }
        if !any_used {
            continue;
        }
        infos.filters.push(filter_names(&rec));
        infos.variant_lengths.push(variant_length(&rec));
        infos.violations.push(any_violation);
        for i in 0..infos.flags.names.len() {
            let set = crate::evaluator::has_flag(&rec, &infos.flags.names[i]);
            infos.flags.values[i].push(set);
        }
        for i in 0..infos.floats.names.len() {
            let name = infos.floats.names[i].clone();
            let value = info_value(&rec, &name, info_types.get(&name).map(String::as_str))?;
            infos.floats.values[i].push(value);
        }
        variant_idx += 1;
    }

    let trio_text = json_list(&trios, trio_json);
    let html = TEMPLATE.replace("<VARIANT_JSON>", &info_json(&infos)).replace("<TRIO_JSON>", &trio_text);
    std::fs::write(&args.html, html).with_context(|| format!("couldn't open output html file:{}", args.html))?;
    eprintln!("[slivar] wrote output to:{}", args.html);
    eprintln!("number of infos:{}", infos.variant_lengths.len());
    for t in &trios {
        eprintln!("trio:{}", t.variant_idxs.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trio() -> Trio {
        Trio { sample_id: "kid".into(), kid: 0, dad: 1, mom: 2, columns: Columns::default(), variant_idxs: vec![], violations: vec![] }
    }

    #[test]
    fn numbers_drop_trailing_zeros() {
        assert_eq!(number(0.0), "0");
        assert_eq!(number(0.5), "0.5");
        assert_eq!(number(99.0), "99");
        assert_eq!(number(100.0), "100");
        assert_eq!(number(0.12345), "0.123");
        assert_eq!(number(-2.5), "-2.5");
        assert_eq!(number(f32::NAN), "NaN");
        assert_eq!(number(f32::INFINITY), "Infinity");
    }

    #[test]
    fn violations_and_inheritance() {
        let t = trio();
        // kid, dad, mom
        assert!(violation(&t, &[1, 0, 0], &[]).ok().unwrap());
        assert!(violation(&t, &[2, 1, 0], &[]).ok().unwrap());
        assert!(violation(&t, &[0, 2, 1], &[]).ok().unwrap());
        assert!(!violation(&t, &[1, 1, 0], &[]).ok().unwrap());
        assert!(inherited(&t, &[1, 1, 0], &[]).ok().unwrap());
        assert!(!inherited(&t, &[1, 1, 1], &[]).ok().unwrap());
        // A hom-ref parent with ALT reads disqualifies the site.
        assert!(violation(&t, &[1, 0, 0], &[0.5, 0.0, 0.1]).is_err());
        assert!(inherited(&t, &[1, 1, 0], &[0.5, 0.5, 0.1]).is_err());
        assert!(inherited(&t, &[1, 1, 0], &[0.5, 0.5, 0.0]).ok().unwrap());
    }

    #[test]
    fn trio_minimum_ignores_missing_values() {
        let nan = f32::NAN;
        assert_eq!(min_present(min_present(50.0, nan), 60.0), 50.0);
        assert_eq!(min_present(min_present(50.0, 40.0), nan), 40.0);
        assert_eq!(min_present(min_present(nan, nan), 60.0), 60.0);
        assert!(min_present(min_present(nan, nan), nan).is_nan());
    }

    #[test]
    fn json_shapes() {
        let mut c: Columns<f32> = Columns::default();
        c.add("GQ");
        c.values[0] = vec![99.0, 20.5];
        assert_eq!(float_columns_json(&c), "{GQ:[99,20.5]\n}");
        assert_eq!(json_string("a\"b"), "\"a\\\"b\"");
        assert_eq!(bools(&[true, false]), "[true,false]");
        assert_eq!(bools(&[]), "[]");
    }
}
