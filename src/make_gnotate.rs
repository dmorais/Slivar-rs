//! `make-gnotate`: build a gnotate archive from one or more VCFs.

use crate::gnotate::{cmp_pfra, decode, encode, parse_value, sanitize_chrom, Pfra, MAX_COMBINED_LEN, MAX_POSITION};
use crate::vcfio::VcfReader;
use anyhow::{anyhow, bail, Context, Result};
use clap::Args;
use rust_htslib::bcf::header::TagType;
use rust_htslib::bcf::Record;
use std::io::Write;

#[derive(Args, Debug)]
pub struct MakeGnotateArgs {
    /// prefix for output
    #[arg(long, default_value = "gno")]
    pub prefix: String,
    /// field(s) to pull from VCF. format is source:dest[:min|max|sum[:default]]. e.g. AF_popmax:gnomad_popmax_af
    #[arg(short = 'f', long = "field")]
    pub field: Vec<String>,
    /// optional usage message (or license) to associate with the gnotate file
    #[arg(short = 'm', long)]
    pub message: Option<String>,
    /// paths to vcf files
    pub vcfs: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Combine {
    Min,
    Max,
    Sum,
}

impl Combine {
    fn apply(self, a: f32, b: f32) -> f32 {
        match self {
            // Written as upstream does, so NaN handling is the same.
            Combine::Min => if a < b { a } else { b },
            Combine::Max => if a > b { a } else { b },
            Combine::Sum => a + b,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Unknown,
    Int,
    Float,
}

#[derive(Debug, Clone, PartialEq)]
struct Field {
    /// INFO field in the source VCF.
    source: String,
    /// Name in the archive and in annotated files.
    name: String,
    combine: Combine,
    default: f32,
    kind: Kind,
}

/// Parse `AF_popmax:gnomad_af:max:-1`; everything after the source is optional.
fn parse_fields(args: &[String]) -> Result<Vec<Field>> {
    args.iter()
        .map(|arg| {
            let t: Vec<&str> = arg.split(':').collect();
            let combine = match t.get(2).copied().unwrap_or("max") {
                "min" => Combine::Min,
                "max" => Combine::Max,
                "sum" => Combine::Sum,
                other => bail!("unknown way to combine duplicates '{other}' in field '{arg}': use min, max or sum"),
            };
            let default = t.get(3).copied().unwrap_or("-1");
            Ok(Field {
                source: t[0].to_string(),
                name: t.get(1).copied().unwrap_or(t[0]).to_string(),
                combine,
                default: parse_value(default).with_context(|| format!("bad default value '{default}' in field '{arg}'"))?,
                kind: Kind::Unknown,
            })
        })
        .collect()
}

/// Decide, from the first VCF's header, whether a field is read as Integer or Float.
fn initialize(field: &mut Field, rec: &Record) -> Result<()> {
    field.kind = match rec.header().info_type(field.source.as_bytes()) {
        Ok((TagType::Integer, _)) => {
            eprintln!("[slivar] using type int for \"{}\"", field.source);
            Kind::Int
        }
        Ok((TagType::Float, _)) => {
            eprintln!("[slivar] using type float for \"{}\"", field.source);
            Kind::Float
        }
        Ok(_) => bail!("[slivar] error. unexpected type for \"{}\"; only Integer and Float are supported", field.source),
        Err(_) => bail!("tag:{} not found in vcf", field.source),
    };
    Ok(())
}

fn field_value(field: &Field, rec: &Record) -> f32 {
    let tag = field.source.as_bytes();
    match field.kind {
        Kind::Int => match rec.info(tag).integer() {
            Ok(Some(v)) if !v.is_empty() => v[0] as f32,
            _ => field.default,
        },
        _ => match rec.info(tag).float() {
            Ok(Some(v)) if !v.is_empty() => v[0],
            _ => field.default,
        },
    }
}

struct LongValue {
    allele: Pfra,
    values: Vec<f32>,
}

#[derive(Default)]
struct ChromData {
    keyed: Vec<(u64, Vec<f32>)>,
    longs: Vec<LongValue>,
}

/// Record one variant. Variants without an ALT allele are skipped.
fn add_variant(rec: &Record, fields: &mut [Field], data: &mut ChromData) -> Result<()> {
    let alleles = rec.alleles();
    let Some(alt) = alleles.get(1) else { return Ok(()) };
    let reference = String::from_utf8_lossy(alleles[0]).into_owned();
    let alternate = String::from_utf8_lossy(alt).into_owned();
    drop(alleles);
    let filtered = rec.filters().any(|id| rec.header().id_to_name(id) != b"PASS");
    // The archive format stores 28 bits of position. Upstream wraps larger
    // positions onto small ones (and aborts for long alleles), which later
    // annotates unrelated sites; refuse instead.
    if rec.pos() > i64::from(MAX_POSITION) {
        bail!(
            "position {} is beyond the gnotate format's limit of {}: this chromosome is too long to be stored",
            rec.pos() + 1,
            u64::from(MAX_POSITION) + 1
        );
    }
    let position = rec.pos() as u32;
    let key = encode(position, &reference, &alternate, filtered);
    let mut values = Vec::with_capacity(fields.len());
    for field in fields.iter_mut() {
        if field.kind == Kind::Unknown {
            initialize(field, rec)?;
        }
        values.push(field_value(field, rec));
    }
    if reference.len() + alternate.len() > MAX_COMBINED_LEN {
        // `position` comes back from the key, so it is truncated the same way.
        let allele = Pfra { position: decode(key).position, filter: filtered, reference, alternate };
        data.longs.push(LongValue { allele, values: values.clone() });
    }
    data.keyed.push((key, values));
    Ok(())
}

/// Format a value as upstream writes it in long-alleles.txt: C's `%.16g`
/// applied to the value widened to f64, with `.0` appended to integers.
fn format_value(v: f32) -> String {
    let x = f64::from(v);
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0.0".into() } else { "0.0".into() };
    }
    // 16 significant digits: one before the point, 15 after, in exponent form.
    let sci = format!("{x:.15e}");
    let (mantissa, exp) = sci.split_once('e').expect("exponent form");
    let exp: i32 = exp.parse().expect("exponent");
    let mut text = if (-4..16).contains(&exp) {
        let decimals = (15 - exp).max(0) as usize;
        let fixed = format!("{x:.decimals$}");
        if fixed.contains('.') { fixed.trim_end_matches('0').trim_end_matches('.').to_string() } else { fixed }
    } else {
        let m = if mantissa.contains('.') { mantissa.trim_end_matches('0').trim_end_matches('.') } else { mantissa };
        format!("{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    };
    if !text.contains(['.', 'e']) {
        text.push_str(".0");
    }
    text
}

/// Collapse entries with the same key, combining their values in input order.
fn dedup_keyed(mut keyed: Vec<(u64, Vec<f32>)>, fields: &[Field]) -> (Vec<(u64, Vec<f32>)>, usize) {
    keyed.sort_by_key(|(k, _)| *k);
    let mut out: Vec<(u64, Vec<f32>)> = Vec::with_capacity(keyed.len());
    let mut dups = 0;
    for (key, values) in keyed {
        match out.last_mut() {
            Some((last_key, last_values)) if *last_key == key => {
                if !decode(key).reference.is_empty() {
                    dups += 1;
                }
                for (i, f) in fields.iter().enumerate() {
                    last_values[i] = f.combine.apply(last_values[i], values[i]);
                }
            }
            _ => out.push((key, values)),
        }
    }
    (out, dups)
}

/// Collapse identical long alleles (same position, alleles and filter).
fn dedup_longs(mut longs: Vec<LongValue>, fields: &[Field]) -> Vec<LongValue> {
    longs.sort_by(|a, b| cmp_pfra(&a.allele, &b.allele));
    let mut out: Vec<LongValue> = Vec::with_capacity(longs.len());
    for long in longs {
        match out.last_mut() {
            Some(last) if last.allele == long.allele => {
                for (i, f) in fields.iter().enumerate() {
                    last.values[i] = f.combine.apply(last.values[i], long.values[i]);
                }
            }
            _ => out.push(long),
        }
    }
    out
}

fn long_alleles_text(longs: &[LongValue], fields: &[Field]) -> String {
    if longs.is_empty() {
        return String::new();
    }
    let names: Vec<&str> = fields.iter().map(|f| f.source.as_str()).collect();
    let mut text = format!("position\treference\talternate\tfilter\t{}\n", names.join("|"));
    for l in longs {
        let values: Vec<String> = l.values.iter().map(|&v| format_value(v)).collect();
        text.push_str(&format!("{}\t{}\t{}\t{}\t{}\n", l.allele.position, l.allele.reference, l.allele.alternate, l.allele.filter, values.join("|")));
    }
    text
}

type Zip = zip::ZipWriter<std::fs::File>;

fn add_entry(zip: &mut Zip, name: &str, bytes: &[u8]) -> Result<()> {
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    zip.start_file(name, options).with_context(|| format!("couldn't add {name} to the archive"))?;
    zip.write_all(bytes).with_context(|| format!("couldn't write {name} to the archive"))
}

fn write_chrom(zip: &mut Zip, chrom: &str, data: ChromData, fields: &[Field]) -> Result<()> {
    let chrom = sanitize_chrom(chrom);
    eprintln!("[slivar] writing {} encoded and {} long values for chromosome {chrom}", data.keyed.len(), data.longs.len());
    if data.keyed.is_empty() && data.longs.is_empty() {
        return Ok(());
    }
    let longs = dedup_longs(data.longs, fields);
    let (keyed, dups) = dedup_keyed(data.keyed, fields);
    eprintln!("[slivar] removed {dups} duplicated positions by using the value and chromosome: {chrom}");

    let keys: Vec<u8> = keyed.iter().flat_map(|(k, _)| k.to_le_bytes()).collect();
    add_entry(zip, &format!("sli.var/{chrom}/gnotate-variant.bin"), &keys)?;
    add_entry(zip, &format!("sli.var/{chrom}/long-alleles.txt"), long_alleles_text(&longs, fields).as_bytes())?;
    for (i, f) in fields.iter().enumerate() {
        let column: Vec<u8> = keyed.iter().flat_map(|(_, v)| v[i].to_le_bytes()).collect();
        add_entry(zip, &format!("sli.var/{chrom}/gnotate-{}.bin", f.name), &column)?;
    }
    Ok(())
}

/// Today's date (UTC) as YYYY-MM-DD, from the system clock.
fn today() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Days since 1970-01-01 to a calendar date (proleptic Gregorian).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

pub fn run(args: &MakeGnotateArgs) -> Result<()> {
    if args.vcfs.is_empty() {
        bail!("vcf(s) required");
    }
    let mut prefix = args.prefix.clone();
    if prefix.ends_with('/') {
        prefix.push_str("gnotate");
    }
    if !prefix.ends_with('.') {
        prefix.push('.');
    }
    let mut fields = parse_fields(&args.field)?;
    let mut readers: Vec<VcfReader> = args.vcfs.iter().map(|p| VcfReader::open(p)).collect::<Result<_>>()?;

    let zip_path = format!("{prefix}zip");
    // Build under a temporary name so a failed run never leaves a
    // half-written archive where a complete one is expected.
    let tmp_path = format!("{zip_path}.tmp");
    let result = build(&mut readers, &mut fields, args, &tmp_path);
    match result {
        Ok(()) => {
            std::fs::rename(&tmp_path, &zip_path).with_context(|| format!("couldn't create {zip_path}"))?;
            eprintln!("[slivar] wrote {zip_path}");
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

fn build(readers: &mut [VcfReader], fields: &mut [Field], args: &MakeGnotateArgs, tmp_path: &str) -> Result<()> {
    let file = std::fs::File::create(tmp_path).map_err(|e| anyhow!("could not open zip file {tmp_path}: {e}"))?;
    let mut zip = zip::ZipWriter::new(file);
    let mut chroms = String::new();

    let (first, others) = readers.split_first_mut().expect("at least one VCF");
    let mut rec = first.empty_record();
    let mut data = ChromData::default();
    let mut current: Option<(u32, String)> = None;

    // Variants of the other VCFs on one chromosome, then that chromosome's entries.
    let mut finish_chrom = |chrom: &str, mut data: ChromData, fields: &mut [Field], zip: &mut Zip, chroms: &mut String| -> Result<()> {
        eprintln!("[slivar] kvs.len for {chrom}: {} after {}", data.keyed.len(), args.vcfs[0]);
        for (reader, path) in others.iter_mut().zip(&args.vcfs[1..]) {
            let mut other = reader.empty_record();
            reader.query(chrom)?;
            while reader.read(&mut other)? {
                add_variant(&other, fields, &mut data)?;
            }
            eprintln!("[slivar] kvs.len for {chrom}: {} after {path}", data.keyed.len());
        }
        chroms.push_str(&sanitize_chrom(chrom));
        chroms.push('\n');
        write_chrom(zip, chrom, data, fields)
    };

    while first.read(&mut rec)? {
        if rec.allele_count() > 2 {
            bail!("input should be decomposed and normalized");
        }
        let rid = rec.rid().context("variant without a contig")?;
        if current.as_ref().map(|(r, _)| *r) != Some(rid) {
            if let Some((_, chrom)) = current.take() {
                finish_chrom(&chrom, std::mem::take(&mut data), fields, &mut zip, &mut chroms)?;
            }
            let name = String::from_utf8_lossy(rec.header().rid2name(rid)?).into_owned();
            current = Some((rid, name));
        }
        add_variant(&rec, fields, &mut data)?;
    }
    if let Some((_, chrom)) = current.take() {
        finish_chrom(&chrom, data, fields, &mut zip, &mut chroms)?;
    }

    add_entry(&mut zip, "sli.var/chroms.txt", chroms.as_bytes())?;
    let argv: Vec<String> = std::env::args().skip(2).collect();
    add_entry(&mut zip, "sli.var/args.txt", format!("version:slivar-rs {}\n{}\n", env!("CARGO_PKG_VERSION"), argv.join(" ")).as_bytes())?;
    let names: String = fields.iter().map(|f| format!("{}\n", f.name)).collect();
    add_entry(&mut zip, "sli.var/fields.txt", names.as_bytes())?;
    // Upstream intends to store the user's message but overwrites it with the
    // date. Here both are kept.
    let mut message = format!("created on:{}\n", today());
    if let Some(m) = args.message.as_deref().filter(|m| !m.is_empty() && *m != "nil") {
        message.push_str(m);
        message.push('\n');
    }
    add_entry(&mut zip, "sli.var/message.txt", message.as_bytes())?;
    zip.finish().context("couldn't finish the archive")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(combine: Combine) -> Field {
        Field { source: "AF".into(), name: "af".into(), combine, default: -1.0, kind: Kind::Float }
    }

    #[test]
    fn field_arguments() {
        let f = parse_fields(&["AF_popmax".to_string(), "AC:gno_ac:sum:0".to_string(), "NH:gno_nh:min".to_string()]).unwrap();
        assert_eq!((f[0].source.as_str(), f[0].name.as_str(), f[0].combine, f[0].default), ("AF_popmax", "AF_popmax", Combine::Max, -1.0));
        assert_eq!((f[1].name.as_str(), f[1].combine, f[1].default), ("gno_ac", Combine::Sum, 0.0));
        assert_eq!((f[2].combine, f[2].default), (Combine::Min, -1.0));
        assert!(parse_fields(&["AF:x:median".to_string()]).is_err());
        assert!(parse_fields(&["AF:x:max:abc".to_string()]).is_err());
    }

    #[test]
    fn values_format_like_upstream() {
        // Strings taken from long-alleles.txt written by upstream slivar 0.3.4.
        assert_eq!(format_value(0.5), "0.5");
        assert_eq!(format_value(20.0), "20.0");
        assert_eq!(format_value(0.3), "0.300000011920929");
        assert_eq!(format_value(0.0625), "0.0625");
        assert_eq!(format_value(f32::NAN), "nan");
        assert_eq!(format_value(-1.0), "-1.0");
    }

    #[test]
    fn duplicate_keys_are_combined_in_input_order() {
        let fields = [field(Combine::Max)];
        let a = encode(99, "A", "G", false);
        let b = encode(99, "A", "T", true);
        let (out, dups) = dedup_keyed(vec![(b, vec![0.1]), (a, vec![0.1]), (a, vec![0.25])], &fields);
        assert_eq!(out, vec![(a, vec![0.25]), (b, vec![0.1])]);
        assert_eq!(dups, 1);
        let (out, _) = dedup_keyed(vec![(a, vec![1.0]), (a, vec![2.0]), (a, vec![4.0])], &[field(Combine::Sum)]);
        assert_eq!(out, vec![(a, vec![7.0])]);
        let (out, _) = dedup_keyed(vec![(a, vec![3.0]), (a, vec![2.0])], &[field(Combine::Min)]);
        assert_eq!(out, vec![(a, vec![2.0])]);
    }

    #[test]
    fn long_alleles_sort_and_combine() {
        let mk = |alt: &str, filter: bool, v: f32| LongValue {
            allele: Pfra { position: 299, filter, reference: "G".into(), alternate: alt.into() },
            values: vec![v],
        };
        let t = "CCCCCCCCCCCCCCCCT";
        let out = dedup_longs(vec![mk(t, false, 0.125), mk("CCCCCCCCCCCCCCCC", false, 0.5), mk(t, false, 0.3), mk(t, true, 0.9)], &[field(Combine::Max)]);
        let got: Vec<(usize, bool, f32)> = out.iter().map(|l| (l.allele.alternate.len(), l.allele.filter, l.values[0])).collect();
        assert_eq!(got, vec![(16, false, 0.5), (17, false, 0.3), (17, true, 0.9)]);
        let text = long_alleles_text(&out, &[field(Combine::Max)]);
        assert!(text.starts_with("position\treference\talternate\tfilter\tAF\n299\tG\tCCCCCCCCCCCCCCCC\tfalse\t0.5\n"));
        assert_eq!(long_alleles_text(&[], &[field(Combine::Max)]), "");
    }

    #[test]
    fn dates_from_day_counts() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(20_791), (2026, 12, 4));
    }
}
