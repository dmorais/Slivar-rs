//! `tsv`: turn a filtered VCF into a tab-separated table, one row per
//! (variant, sample, inheritance mode).

use crate::evaluator::{info_string, record_gt_class};
use crate::impact::{self, GeneFields, ImpactOrder};
use crate::numfmt::{c_g, nim_float};
use crate::ped::{self, Sample};
use crate::vcfio::{FormatBuffer, VcfReader};
use anyhow::{bail, Context, Result};
use clap::Args;
use rust_htslib::bcf::Record;
use std::collections::HashMap;
use std::io::Write;

#[derive(Args, Debug)]
pub struct TsvArgs {
    /// ped file describing the trios in the VCF
    #[arg(short = 'p', long)]
    pub ped: Option<String>,
    /// INFO field containing the gene name and impact. Usually CSQ or BCSQ
    #[arg(short = 'c', long = "csq-field")]
    pub csq_field: Option<String>,
    /// CSQ sub-field(s) to extract (in addition to gene, impact, transcript). may be specified multiple times
    #[arg(long = "csq-column")]
    pub csq_column: Vec<String>,
    /// INFO field(s) that contains list of samples that have passed previous filters. can be specified multiple times
    #[arg(short = 's', long = "sample-field")]
    pub sample_field: Vec<String>,
    /// tab-separated lookup of gene (column 1) to description (column 2) to add to output. the gene is case-sensitive. can be specified multiple times
    #[arg(short = 'g', long = "gene-description")]
    pub gene_description: Vec<String>,
    /// ordering of impacts to override the default
    #[arg(long = "impact-order")]
    pub impact_order: Option<String>,
    /// INFO field(s) that should be added to output (e.g. gnomad_popmax_af); 'ID' or 'QUAL' report those variant fields
    #[arg(short = 'i', long = "info-field")]
    pub info_field: Vec<String>,
    /// path to output tab-separated file
    #[arg(short = 'o', long, default_value = "/dev/stdout")]
    pub out: String,
    /// input VCF
    #[arg(default_value = "/dev/stdin")]
    pub vcf: String,
}

/// Gene -> description, from a two-column file. Repeated genes are joined with `;`.
fn parse_gene_descriptions(text: &str) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.trim_matches(['\r', '\n', ' ']).split('\t').collect();
        let Some(description) = cols.get(1) else { continue };
        out.entry(cols[0].to_string()).and_modify(|d| *d = format!("{d};{description}")).or_insert_with(|| description.to_string());
    }
    out
}

/// Positions of extra CSQ columns the user asked for.
struct CsqLayout {
    fields: GeneFields,
    extra: Vec<usize>,
}

/// Gene names, or `gene/consequence/transcript[/extra...]` per transcript,
/// without repeats and in order of first appearance.
fn gene_info(csqs: &str, layout: &CsqLayout, just_gene: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for transcript in csqs.split(',') {
        let cols: Vec<&str> = transcript.split('|').collect();
        let get = |i: usize| cols.get(i).copied().unwrap_or("");
        let mut key = get(layout.fields.gene).trim().to_string();
        if !just_gene {
            key.push_str(&format!("/{}/{}", get(layout.fields.consequence), get(layout.fields.transcript)));
            for &i in &layout.extra {
                key.push('/');
                key.push_str(get(i));
            }
        }
        if key.trim().is_empty() || out.contains(&key) {
            continue;
        }
        out.push(key);
    }
    out
}

/// The consequence entries that have both a gene and a consequence column.
/// Shorter ones (bcftools writes `@position` back-references) are dropped,
/// as `compound-hets` does.
fn complete_entries(csqs: &str, fields: &GeneFields) -> String {
    let needed = fields.gene.max(fields.consequence);
    csqs.split(',').filter(|e| e.split('|').count() > needed).collect::<Vec<_>>().join(",")
}

/// Per sample: (reads in total, reads supporting any alternate allele), from
/// an AD vector with one value per allele. `None` where AD is missing.
fn sample_depths(ad: &[i32], n_samples: usize) -> Vec<Option<(i64, i64)>> {
    if n_samples == 0 || ad.is_empty() || !ad.len().is_multiple_of(n_samples) {
        return Vec::new();
    }
    // htslib marks a missing value with i32::MIN and the end of a short vector with i32::MIN + 1.
    let present = |v: i32| v > i32::MIN + 1;
    ad.chunks(ad.len() / n_samples)
        .map(|values| {
            if !values.first().is_some_and(|&r| present(r)) {
                return None;
            }
            let total: i64 = values.iter().filter(|&&v| present(v)).map(|&v| i64::from(v)).sum();
            Some((total, total - i64::from(values[0])))
        })
        .collect()
}

/// GQ per sample, whether the header declares it Integer or Float.
fn types_gq(buffer: &mut FormatBuffer, rec: &Record) -> Option<Vec<Option<f32>>> {
    if let Some(v) = buffer.integers(rec, "GQ") {
        return Some(v.iter().map(|&x| (x > i32::MIN + 1).then_some(x as f32)).collect());
    }
    // Missing floats are the two NaN patterns htslib reserves.
    buffer.floats(rec, "GQ").map(|v| v.iter().map(|&x| (!matches!(x.to_bits(), 0x7F80_0001 | 0x7F80_0002)).then_some(x)).collect())
}

/// Per-sample genotype (alts), depths (total, alternate) and GQ of one record.
type Decoded = (Vec<i8>, Vec<Option<(i64, i64)>>, Vec<Option<f32>>);

/// A trio of values for (sample, dad, mom); `.` where a parent is absent.
/// Leading and trailing commas are trimmed, as upstream does.
fn trio_column(sample: &Sample, me: usize, value: impl Fn(usize) -> Option<String>) -> String {
    let cell = |i: Option<usize>| i.and_then(&value).unwrap_or_else(|| ".".to_string());
    format!("{},{},{}", cell(Some(me)), cell(sample.dad), cell(sample.mom)).trim_matches(',').to_string()
}

/// An INFO field (or ID / QUAL) as text for the table.
fn info_column(rec: &Record, field: &str, types: &HashMap<String, String>) -> String {
    match field {
        "ID" => return String::from_utf8_lossy(&rec.id()).into_owned(),
        "QUAL" => {
            let q = rec.qual();
            return if q.is_nan() { "nan".to_string() } else { format!("{q:.1}") };
        }
        _ => {}
    }
    let tag = field.as_bytes();
    match types.get(field).map(String::as_str) {
        Some("String") => info_string(rec, field).unwrap_or_default(),
        Some("Integer") => match rec.info(tag).integer() {
            Ok(Some(v)) => v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(","),
            _ => ".".to_string(),
        },
        Some("Float") => match rec.info(tag).float() {
            // A NaN prints without its sign, as upstream.
            Ok(Some(v)) => v.iter().map(|&x| if x.is_nan() { "nan".to_string() } else { c_g(f64::from(x), 6) }).collect::<Vec<_>>().join(","),
            _ => ".".to_string(),
        },
        Some("Flag") => {
            if crate::evaluator::has_flag(rec, field) { field.to_string() } else { String::new() }
        }
        _ => {
            eprintln!("[slivar] type unknown for field:{field}");
            ".".to_string()
        }
    }
}

pub fn run(args: &TsvArgs) -> Result<()> {
    let with_ped = args.ped.as_deref().is_some_and(|p| !p.is_empty());
    let extra = if with_ped {
        "(sample,dad,mom)"
    } else {
        eprintln!("[slivar] no ped file specified, not able to determine family relationships.");
        ""
    };
    if args.sample_field.is_empty() {
        bail!("must specify at least one --sample-field");
    }
    let mut reader = VcfReader::open(&args.vcf).map_err(|_| anyhow::anyhow!("[slivar tsv] couldn't open vcf:{}", args.vcf))?;
    let declared = reader.info_declarations();
    let types: HashMap<String, String> = declared.iter().map(|(id, ty, _)| (id.clone(), ty.clone())).collect();

    let descriptions: Vec<HashMap<String, String>> = args
        .gene_description
        .iter()
        .map(|p| std::fs::read(p).map(|b| parse_gene_descriptions(&String::from_utf8_lossy(&b))).with_context(|| format!("couldn't open gene description file: {p}")))
        .collect::<Result<_>>()?;

    let mut header = vec!["mode".to_string(), "family_id".into(), "sample_id".into(), "chr:pos:ref:alt".into(), format!("genotype{extra}")];
    for f in &args.info_field {
        if f != "ID" && f != "QUAL" && !types.contains_key(f) {
            bail!("INFO field {f} is not defined in the header of {}", args.vcf);
        }
        header.push(f.clone());
    }

    let impact_order: ImpactOrder = match args.impact_order.as_deref().filter(|p| !p.is_empty()) {
        Some(path) => impact::parse_order(&std::fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).with_context(|| format!("couldn't open impact order file: {path}"))?),
        None => impact::default_order(),
    };

    let csq_field = args.csq_field.as_deref().filter(|c| !c.is_empty());
    let layout = match csq_field {
        Some(field) => {
            // The requested field's description, else the first of CSQ, BCSQ, ANN that has one.
            let description = [field, "CSQ", "BCSQ", "ANN"]
                .iter()
                .find_map(|f| declared.iter().find(|(id, _, _)| id == f).map(|(_, _, d)| d.clone()))
                .with_context(|| format!("consequence field: {field} not found in header"))?;
            let fields = impact::gene_fields(field, &description).map_err(anyhow::Error::msg)?.with_context(|| format!("[slivar] gene field not found in the description of {field}"))?;
            let extra_columns = args
                .csq_column
                .iter()
                .map(|c| fields.columns.iter().position(|x| *x == c.to_ascii_uppercase()).with_context(|| format!("[slivar] requested csq column '{c}' not found in {:?}", fields.columns)))
                .collect::<Result<Vec<usize>>>()?;
            header.push("gene".into());
            header.push("highest_impact".into());
            Some(CsqLayout { fields, extra: extra_columns })
        }
        None => None,
    };

    for f in &args.sample_field {
        if types.get(f).map(String::as_str) != Some("String") {
            bail!("sample field {f} must be an INFO field of Type=String in {}", args.vcf);
        }
    }

    let vcf_samples = reader.samples();
    let samples = if with_ped {
        let matched = ped::match_to_vcf(ped::parse_ped(args.ped.as_deref().unwrap_or_default())?, &vcf_samples);
        let ids: Vec<&str> = matched.iter().map(|s| s.id.as_str()).collect();
        reader.set_samples(&ids)?;
        matched
    } else {
        ped::from_vcf_samples(&vcf_samples)
    };
    let by_id: HashMap<&str, usize> = samples.iter().enumerate().map(|(i, s)| (s.id.as_str(), i)).collect();

    header.push(format!("depths{extra}"));
    header.push(format!("allele_balance{extra}"));
    header.push(format!("gq{extra}"));
    if layout.is_some() {
        let mut name = "gene_impact_transcript".to_string();
        if !args.csq_column.is_empty() {
            name.push_str(&format!("_{}", args.csq_column.join("_")));
        }
        header.push(name);
        for i in 0..descriptions.len() {
            header.push(format!("gene_description_{}", i + 1));
        }
    }

    let mut out: Box<dyn Write> = if args.out == "/dev/stdout" {
        Box::new(std::io::BufWriter::new(std::io::stdout()))
    } else {
        Box::new(std::io::BufWriter::new(std::fs::File::create(&args.out).with_context(|| format!("couldn't open output file:{}", args.out))?))
    };
    writeln!(out, "#{}", header.join("\t"))?;

    let mut buffer = FormatBuffer::default();
    let mut rec = reader.empty_record();
    while reader.read(&mut rec)? {
        // Genotypes, depths and GQ are decoded once per variant, on first need.
        let mut decoded: Option<Decoded> = None;
        for field in &args.sample_field {
            let Some(listed) = info_string(&rec, field) else { continue };
            if decoded.is_none() {
                let alts = record_gt_class(&rec, &mut buffer);
                let n = samples.len();
                let ad = buffer.integers(&rec, "AD").map(|v| sample_depths(&v, n)).unwrap_or_default();
                let gq = match types_gq(&mut buffer, &rec) {
                    Some(v) if v.len() == n => v,
                    _ => Vec::new(),
                };
                decoded = Some((alts, ad, gq));
            }
            let (alts, ad, gq) = decoded.as_ref().expect("decoded above");
            let is_comphet = field == "slivar_comphet";
            for entry in listed.split(',') {
                // A compound-het entry is sample/gene/id/chrom/pos/ref/alt.
                let sample_id = if is_comphet { entry.split('/').next().unwrap_or(entry) } else { entry };
                let Some(&si) = by_id.get(sample_id) else { continue };
                let sample = &samples[si];

                let chrom = rec.rid().and_then(|r| rec.header().rid2name(r).ok()).map(|c| String::from_utf8_lossy(c).into_owned()).unwrap_or_default();
                let alleles = rec.alleles();
                let alt_text = alleles[1..].iter().map(|a| String::from_utf8_lossy(a).into_owned()).collect::<Vec<_>>().join(",");
                let mut mode = field.clone();
                if is_comphet {
                    // The pair id lets a spreadsheet keep the two variants together.
                    if let Some(id) = entry.split('/').nth(2) {
                        mode.push_str(&format!("_{id}"));
                    }
                }
                let mut line = vec![mode, sample.family_id.clone(), sample.id.clone(), format!("{chrom}:{}:{}:{alt_text}", rec.pos() + 1, String::from_utf8_lossy(alleles[0]))];
                drop(alleles);

                line.push(trio_column(sample, si, |i| alts.get(i).map(|a| a.to_string())));
                for f in &args.info_field {
                    line.push(info_column(&rec, f, &types));
                }

                let csqs = layout.as_ref().and_then(|l| info_string(&rec, &l.fields.csq_field).map(|c| complete_entries(&c, &l.fields)));
                let mut genes: Vec<String> = Vec::new();
                if let Some(l) = &layout {
                    genes = csqs.as_deref().map(|c| gene_info(c, l, true)).unwrap_or_default();
                    line.push(genes.join(";"));
                    line.push(match csqs.as_deref().filter(|c| !c.is_empty()) {
                        Some(c) => {
                            let h = impact::highest_impact(c, &l.fields, &impact_order, |m| eprintln!("{m}"));
                            format!("{:02}_{}", h.order, h.impact)
                        }
                        None => String::new(),
                    });
                }

                let depths = |i: usize| ad.get(i).copied().flatten();
                line.push(trio_column(sample, si, |i| depths(i).map(|(total, _)| total.to_string())));
                line.push(trio_column(sample, si, |i| depths(i).map(|(total, alt)| c_g(f64::from(alt as f32 / total.max(1) as f32), 6))));
                line.push(trio_column(sample, si, |i| gq.get(i).copied().flatten().map(nim_float)));

                if let Some(l) = &layout {
                    line.push(csqs.as_deref().map(|c| gene_info(c, l, false).join(";")).unwrap_or_default());
                    for table in &descriptions {
                        let mut text = String::new();
                        for (gi, gene) in genes.iter().enumerate() {
                            let Some(d) = table.get(gene).filter(|d| !d.is_empty()) else { continue };
                            text.push_str(d);
                            if gi + 1 < genes.len() {
                                text.push_str(";;");
                            }
                        }
                        line.push(text.trim_matches(';').to_string());
                    }
                }
                writeln!(out, "{}", line.join("\t"))?;
            }
        }
    }
    out.flush().with_context(|| format!("error writing {}", args.out))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(extra: Vec<usize>) -> CsqLayout {
        let fields = impact::gene_fields("BCSQ", "x. Format: '[*]consequence|gene|transcript|biotype[|strand|amino_acid_change|dna_change]'").unwrap().unwrap();
        CsqLayout { fields, extra }
    }

    #[test]
    fn genes_and_transcripts_without_repeats() {
        let csq = "missense|ABC|T1|pc|+|1A>B|5A>G,synonymous|ABC|T2|pc|+|2A>A|6A>G,missense|ABC|T1|pc|+|1A>B|5A>G,intron|XYZ|T9|pc";
        assert_eq!(gene_info(csq, &layout(vec![]), true), vec!["ABC", "XYZ"]);
        assert_eq!(gene_info(csq, &layout(vec![]), false), vec!["ABC/missense/T1", "ABC/synonymous/T2", "XYZ/intron/T9"]);
        // An extra column missing from a short entry is empty.
        assert_eq!(gene_info(csq, &layout(vec![6]), false), vec!["ABC/missense/T1/5A>G", "ABC/synonymous/T2/6A>G", "XYZ/intron/T9/"]);
        assert!(gene_info("|||", &layout(vec![]), true).is_empty());
    }

    #[test]
    fn trio_columns_trim_commas_only() {
        let ped = "f kid dad mom 1 2\nf dad 0 0 1 1\nf mom 0 0 2 1\n";
        let vcf: Vec<String> = ["kid", "dad", "mom"].iter().map(|s| s.to_string()).collect();
        let s = ped::match_to_vcf(ped::parse_ped_str(ped).unwrap(), &vcf);
        assert_eq!(trio_column(&s[0], 0, |i| Some((i * 10).to_string())), "0,10,20");
        // A founder has no parents: dots stay.
        assert_eq!(trio_column(&s[1], 1, |i| Some(i.to_string())), "1,.,.");
        assert_eq!(trio_column(&s[0], 0, |_| None), ".,.,.");
        assert_eq!(trio_column(&s[0], 0, |i| Some(if i == 1 { "x".to_string() } else { String::new() })), "x");
    }

    #[test]
    fn depths_use_one_value_per_allele() {
        let (missing, end) = (i32::MIN, i32::MIN + 1);
        // Three alleles, three samples.
        assert_eq!(sample_depths(&[10, 5, 7, 100, 0, 50, 20, 30, 0], 3), vec![Some((22, 12)), Some((150, 50)), Some((50, 30))]);
        // A sample without AD, written as `.`.
        assert_eq!(sample_depths(&[10, 5, missing, end, 0, 9], 3), vec![Some((15, 5)), None, Some((9, 9))]);
        assert_eq!(sample_depths(&[missing, missing], 2), vec![None, None]);
        assert!(sample_depths(&[1, 2, 3], 2).is_empty());
    }

    #[test]
    fn incomplete_consequence_entries_are_dropped() {
        let l = layout(vec![]);
        assert_eq!(complete_entries("missense|G1|T1|pc,@599", &l.fields), "missense|G1|T1|pc");
        assert_eq!(complete_entries("@599", &l.fields), "");
    }

    #[test]
    fn gene_descriptions_join_repeats() {
        let d = parse_gene_descriptions("#gene\tdesc\nABC\tfirst\r\nXYZ\tother\nABC\tsecond\nNODESC\n");
        assert_eq!(d["ABC"], "first;second");
        assert_eq!(d["XYZ"], "other");
        assert!(!d.contains_key("NODESC"));
    }
}
