//! `compound-hets`: find pairs of heterozygous variants in the same gene
//! that sit on different parental chromosomes, from a pre-filtered VCF.

use crate::evaluator::{detect_gene_fields_among, info_string, record_genotypes};
use crate::impact::GeneFields;
use crate::ped::{self, Sample};
use crate::vcfio::{FormatBuffer, VcfReader, VcfWriter};
use anyhow::{bail, Context, Result};
use clap::Args;
use rust_htslib::bcf::Record;
use std::collections::{HashMap, HashSet};

const DEFAULT_SKIP: &str = "splice_region,intergenic_region,intron,non_coding_transcript,non_coding,upstream_gene,downstream_gene,non_coding_transcript_exon,NMD_transcript,5_prime_UTR,3_prime_UTR";

#[derive(Args, Debug)]
pub struct CompHetArgs {
    /// input VCF
    #[arg(short = 'v', long, default_value = "/dev/stdin")]
    pub vcf: String,
    /// optional INFO field(s) that contains list of samples (kids) that have passed previous filters. can be specified multiple times. this is needed for multi-family VCFs
    #[arg(short = 's', long = "sample-field")]
    pub sample_field: Vec<String>,
    /// required ped file describing the trios in the VCF
    #[arg(short = 'p', long)]
    pub ped: Option<String>,
    /// skip variants with these impacts (comma-separated)
    #[arg(long, default_value = DEFAULT_SKIP)]
    pub skip: String,
    /// path to output VCF/BCF
    #[arg(short = 'o', long = "out-vcf", default_value = "/dev/stdout")]
    pub out_vcf: String,
    /// allow samples with one or both parent unspecified. any pair of heterozygotes in the same gene is then reported for samples without both parents that don't have kids; with a single parent present some additional filtering is done
    #[arg(short = 'a', long)]
    pub allow_non_trios: bool,
}

/// A sample to test, with the VCF columns of its parents when present.
#[derive(Debug, Clone, PartialEq)]
struct Kid {
    id: String,
    i: usize,
    dad: Option<usize>,
    mom: Option<usize>,
}

/// Genotype classes of one record: `kid` is the class (0 hom-ref, 1 het,
/// 2 hom-alt, -1 unknown; a hemizygous alternate is 2), `parent` the same
/// except that a hemizygous alternate at a biallelic site is 1, since a
/// parent with one X transmits one allele. A kid is read from `kid`, a
/// parent from `parent`. At a multiallelic site the haploid call may be to
/// another ALT than the kid's, so it keeps class 2 (rejected), as a diploid
/// `0/2` is.
#[derive(Clone)]
struct Classes {
    kid: Vec<i8>,
    parent: Vec<i8>,
}

fn record_classes(rec: &Record, buffer: &mut FormatBuffer) -> Classes {
    let gts = record_genotypes(rec, buffer);
    let biallelic = rec.allele_count() == 2;
    Classes { kid: gts.iter().map(|g| g.alts).collect(), parent: gts.iter().map(|g| if biallelic && g.hemi() && g.alts == 2 { 1 } else { g.alts }).collect() }
}

/// The kid is het at site `a` and at least one parent is het there.
fn inherited(kid: usize, dad: usize, mom: usize, a: &Classes) -> bool {
    a.kid[kid] == 1 && (a.parent[mom] == 1 || a.parent[dad] == 1)
}

/// The kid is het at site `a` and both parents are hom-ref there.
fn denovo(kid: usize, dad: usize, mom: usize, a: &Classes) -> bool {
    a.kid[kid] == 1 && a.parent[mom] == 0 && a.parent[dad] == 0
}

/// Is the kid a compound heterozygote for sites `a` and `b`? Either each
/// parent transmits one of the two variants, or one is transmitted and the
/// other is de novo. Err when both parents are required but one is missing
/// from the VCF.
fn is_compound_het(kid: &Kid, a: &Classes, b: &Classes, allow_non_trios: bool) -> Result<bool> {
    if a.kid[kid.i] != 1 || b.kid[kid.i] != 1 {
        return Ok(false);
    }
    let (ka, kb) = (a, b);
    let (a, b) = (&a.parent, &b.parent);
    if allow_non_trios {
        match (kid.dad, kid.mom) {
            (None, None) => return Ok(true),
            // One parent: it must be het at exactly one of the two sites; the
            // missing parent is assumed to carry the other.
            (Some(p), None) | (None, Some(p)) => return Ok((a[p] == 0 && b[p] == 1) || (a[p] == 1 && b[p] == 0)),
            _ => {}
        }
    }
    let (Some(dad), Some(mom)) = (kid.dad, kid.mom) else {
        bail!("sample {} needs both parents in the VCF (or use --allow-non-trios)", kid.id);
    };
    if a[dad] == -1 || a[mom] == -1 || b[dad] == -1 || b[mom] == -1 {
        return Ok(false);
    }
    // A single het among the parents across both sites: only a de novo fits.
    // Sums wrap as upstream's 8-bit arithmetic does (allele indices can be large).
    let sum = |x: i8, y: i8| x.wrapping_add(y);
    if sum(sum(a[dad], a[mom]), sum(b[dad], b[mom])) == 1 {
        return Ok((denovo(kid.i, dad, mom, ka) && inherited(kid.i, dad, mom, kb)) || (denovo(kid.i, dad, mom, kb) && inherited(kid.i, dad, mom, ka)));
    }
    if sum(a[dad], a[mom]) != 1 || sum(b[dad], b[mom]) != 1 {
        return Ok(false);
    }
    // One het parent at each site: they must be different parents.
    Ok(sum(a[dad], b[dad]) == 1 && sum(a[mom], b[mom]) == 1)
}

/// Samples to test: those with both parents named in the pedigree, plus, with
/// `--allow-non-trios`, those nobody in the pedigree names as a parent.
fn select_kids(samples: &[Sample], allow_non_trios: bool) -> Vec<Kid> {
    samples
        .iter()
        .enumerate()
        .filter(|(_, s)| (allow_non_trios && s.ped_kids == 0) || (s.dad_declared() && s.mom_declared()))
        .map(|(i, s)| Kid { id: s.id.clone(), i, dad: s.dad, mom: s.mom })
        .collect()
}

/// Upstream's expansion of `--skip`: lower-cased, and each impact also in its
/// other spelling (with or without `_variant`).
fn skip_impacts(arg: &str) -> Vec<String> {
    let mut skip: Vec<String> = arg.to_ascii_lowercase().trim().split(',').map(String::from).collect();
    let mut extra: Vec<String> = Vec::new();
    for sk in &skip {
        match sk.strip_suffix("_variant") {
            Some(stem) => extra.push(stem.to_string()),
            None => extra.push(format!("{sk}_variant")),
        }
        if extra.last().is_some_and(|last| skip.contains(last)) {
            extra.pop();
        }
    }
    skip.extend(extra);
    skip
}

fn variant_key(rec: &Record) -> Result<String> {
    let chrom = rec.rid().and_then(|r| rec.header().rid2name(r).ok()).context("variant without a contig")?;
    let alleles = rec.alleles();
    let alts: Vec<String> = alleles[1..].iter().map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    Ok(format!("{}/{}/{}/{}", String::from_utf8_lossy(chrom), rec.pos() + 1, String::from_utf8_lossy(alleles[0]), alts.join(",")))
}

/// Append `sample/gene/id/chrom/pos/ref/alt` of the partner variant to the
/// record's slivar_comphet INFO value. `tsv` parses this format.
fn add_comphet(rec: &mut Record, partner_key: &str, gene: &str, sample: &str, id: usize) -> Result<()> {
    let mut value = info_string(rec, "slivar_comphet").unwrap_or_default();
    if value.len() > 1 {
        value.push(',');
    }
    value.push_str(&format!("{sample}/{gene}/{id}/{partner_key}"));
    rec.push_info_string(b"slivar_comphet", &[value.as_bytes()]).context("error setting slivar_comphet")
}

/// The union of the sample ids listed in the given INFO fields.
fn listed_samples(rec: &Record, sample_fields: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    for field in sample_fields {
        if let Some(value) = info_string(rec, field) {
            out.extend(value.split(',').map(String::from));
        }
    }
    out
}

/// One chromosome's candidate variants, grouped by gene in insertion order.
/// Each (gene, variant) pair owns its own copy of the record, as upstream
/// does: a variant in two genes is annotated per gene, and only the copy
/// found first is written.
#[derive(Default)]
struct GeneTable {
    genes: Vec<(String, Vec<usize>)>,
    by_name: HashMap<String, usize>,
    records: Vec<Record>,
}

impl GeneTable {
    fn add(&mut self, gene: &str, rec: &Record) {
        self.records.push(rec.clone());
        let index = self.records.len() - 1;
        match self.by_name.get(gene) {
            Some(&g) => self.genes[g].1.push(index),
            None => {
                self.by_name.insert(gene.to_string(), self.genes.len());
                self.genes.push((gene.to_string(), vec![index]));
            }
        }
    }
}

struct Caller<'a> {
    kids: &'a [Kid],
    sample_fields: &'a [String],
    allow_non_trios: bool,
    next_id: usize,
    /// Compound-het pairs found per kid.
    pairs: Vec<u64>,
    buffer: FormatBuffer,
}

impl Caller<'_> {
    /// Call compound hets in every gene of one chromosome and return the
    /// records to write, sorted by position.
    fn call(&mut self, table: GeneTable) -> Result<Vec<Record>> {
        let GeneTable { genes, mut records, .. } = table;
        let mut found_keys: HashSet<String> = HashSet::new();
        let mut found: Vec<usize> = Vec::new();
        let filtering = !self.sample_fields.is_empty();

        // Upstream visits genes in the order of its hash table; the pair ids
        // and the order of records at one position depend on it.
        let names: Vec<&str> = genes.iter().map(|(g, _)| g.as_str()).collect();
        for gi in crate::nimtable::iteration_order(&names) {
            let (gene, variants) = &genes[gi];
            if variants.len() < 2 {
                continue;
            }
            let keys: Vec<String> = variants.iter().map(|&v| variant_key(&records[v])).collect::<Result<_>>()?;
            let samples: Vec<HashSet<String>> = variants.iter().map(|&v| listed_samples(&records[v], self.sample_fields)).collect();
            let mut alts: Vec<Option<Classes>> = vec![None; variants.len()];
            alts[0] = Some(record_classes(&records[variants[0]], &mut self.buffer));

            for ai in 1..variants.len() {
                if filtering && samples[ai].is_empty() {
                    continue;
                }
                let a = record_classes(&records[variants[ai]], &mut self.buffer);
                if a.kid.is_empty() {
                    // No GT in this record: it cannot be part of a pair.
                    eprintln!("[slivar compound-het] warning: {} has no genotypes; skipping it", keys[ai]);
                    continue;
                }
                alts[ai] = Some(a.clone());
                for (k, kid) in self.kids.iter().enumerate() {
                    if filtering && !samples[ai].contains(&kid.id) {
                        continue;
                    }
                    let Some(&kid_alts) = a.kid.get(kid.i) else {
                        bail!("variant {} has no genotype for sample {}", keys[ai], kid.id);
                    };
                    if kid_alts != 1 {
                        continue;
                    }
                    if !self.allow_non_trios {
                        // A parent named in the pedigree but absent from the VCF counts
                        // as 0 here, as upstream does; the run stops only if this kid is
                        // het at both variants of a pair (see is_compound_het).
                        let of = |parent: Option<usize>| parent.map_or(0, |i| a.parent[i]);
                        let parent_alleles = of(kid.mom).wrapping_add(of(kid.dad));
                        if parent_alleles != 0 && parent_alleles != 1 {
                            continue;
                        }
                    }
                    for bi in 0..ai {
                        if filtering && !samples[bi].contains(&kid.id) {
                            continue;
                        }
                        // A variant skipped above (no listed samples) has no cached genotypes.
                        let Some(b) = alts[bi].as_ref() else { continue };
                        if b.kid.is_empty() || !is_compound_het(kid, &a, b, self.allow_non_trios)? {
                            continue;
                        }
                        for (x, key) in [(variants[ai], &keys[ai]), (variants[bi], &keys[bi])] {
                            if found_keys.insert(key.clone()) {
                                found.push(x);
                            }
                        }
                        if !found_keys.insert(format!("{}||{}||{}", keys[ai], keys[bi], kid.id)) {
                            continue;
                        }
                        self.pairs[k] += 1;
                        add_comphet(&mut records[variants[ai]], &keys[bi], gene, &kid.id, self.next_id)?;
                        add_comphet(&mut records[variants[bi]], &keys[ai], gene, &kid.id, self.next_id)?;
                        self.next_id += 1;
                    }
                }
            }
        }

        // Stable sort: by position, then by reference length.
        found.sort_by(|&x, &y| {
            let (a, b) = (&records[x], &records[y]);
            a.pos().cmp(&b.pos()).then_with(|| a.alleles()[0].len().cmp(&b.alleles()[0].len()))
        });
        let mut slots: Vec<Option<Record>> = records.into_iter().map(Some).collect();
        Ok(found.into_iter().filter_map(|i| slots[i].take()).collect())
    }
}

pub fn run(args: &CompHetArgs) -> Result<()> {
    let Some(ped_path) = args.ped.as_deref().filter(|p| !p.is_empty()) else {
        bail!("--ped is required");
    };
    let skip = skip_impacts(&args.skip);
    let mut reader = VcfReader::open(&args.vcf).map_err(|_| anyhow::anyhow!("couldn't open vcf:{}", args.vcf))?;
    let samples = ped::match_to_vcf(ped::parse_ped(ped_path)?, &reader.samples());
    let ids: Vec<&str> = samples.iter().map(|s| s.id.as_str()).collect();
    reader.set_samples(&ids)?;

    let kids = select_kids(&samples, args.allow_non_trios);
    if kids.is_empty() {
        bail!("[slivar] no trios found for {ped_path} with {}", args.vcf);
    }

    let declared = reader.info_declarations();
    let csq_env = std::env::var("CSQ_FIELD").unwrap_or_default();
    let mut candidates = vec!["ANN", "CSQ", "BCSQ"];
    if !csq_env.is_empty() {
        candidates.push(&csq_env);
    }
    let gene_fields: Vec<GeneFields> = detect_gene_fields_among(&candidates, &|f| declared.iter().find(|(id, _, _)| id == f).map(|(_, _, d)| d.clone()))?;
    if gene_fields.is_empty() {
        bail!("[slivar] error! no gene-like field found in {}", args.vcf);
    }

    // The format of this value is parsed by `tsv`.
    reader.append_header_line("##INFO=<ID=slivar_comphet,Number=.,Type=String,Description=\"compound hets called by slivar. format is sample/gene/id/chrom/pos/ref/alt where id is a unique integer indicating the compound-het pair.\">")?;
    reader.sync()?;
    let mut writer = VcfWriter::create(&args.out_vcf, &reader)?;

    let mut caller = Caller { kids: &kids, sample_fields: &args.sample_field, allow_non_trios: args.allow_non_trios, next_id: 0, pairs: vec![0; kids.len()], buffer: FormatBuffer::default() };
    let mut table = GeneTable::default();
    let mut last_rid: Option<u32> = None;
    let (mut n_candidates, mut n_written) = (0u64, 0u64);
    let mut warned_no_fields = false;
    let mut rec = reader.empty_record();

    while reader.read(&mut rec)? {
        if rec.rid() != last_rid {
            if last_rid.is_some() {
                for mut out in caller.call(std::mem::take(&mut table))? {
                    writer.write(&mut reader, &mut out)?;
                    n_written += 1;
                }
            }
            last_rid = rec.rid();
        }
        // Most records carry no sample tag: test that before copying the CSQ,
        // which is long. Upstream reads the CSQ first (into a reused buffer).
        if !args.sample_field.is_empty() && !args.sample_field.iter().any(|f| info_string(&rec, f).is_some_and(|v| !v.is_empty())) {
            // No sample passed the earlier filters for this variant.
            continue;
        }
        for g in &gene_fields {
            let Some(csqs) = info_string(&rec, &g.csq_field).filter(|c| !c.is_empty()) else { continue };
            if args.sample_field.is_empty() && !warned_no_fields {
                eprintln!("[slivar compound-het] WARNING: no sample fields specified, using only genotypes to call compound hets");
                warned_no_fields = true;
            }
            let mut seen: HashSet<&str> = HashSet::new();
            for csq in csqs.split(',') {
                let fields: Vec<&str> = csq.split('|').collect();
                if g.gene.max(g.consequence) >= fields.len() {
                    eprintln!("[slivar] warning! {} has a CSQ of {csq} which is incomplete. skipping {}", g.csq_field, variant_key(&rec)?);
                    continue;
                }
                let gene = fields[g.gene];
                if gene.is_empty() || seen.contains(gene) {
                    continue;
                }
                if fields[g.consequence].split('&').all(|imp| skip.contains(&imp.to_ascii_lowercase())) {
                    continue;
                }
                table.add(gene, &rec);
                n_candidates += 1;
                seen.insert(gene);
            }
        }
    }
    if last_rid.is_some() {
        for mut out in caller.call(table)? {
            writer.write(&mut reader, &mut out)?;
            n_written += 1;
        }
    }
    writer.finish()?;
    eprintln!("[slivar compound-hets] wrote {n_written} variants that were part of a compound het.");

    // Upstream counts each pair twice (once per variant).
    let mut summary = String::from("sample\tcompound-het\n");
    for (kid, pairs) in kids.iter().zip(&caller.pairs) {
        summary.push_str(&format!("{}\t{}\n", kid.id, pairs * 2));
    }
    match std::env::var("SLIVAR_SUMMARY_FILE") {
        Ok(path) if !path.is_empty() => {
            std::fs::write(&path, summary).with_context(|| format!("[slivar] couldn't open summary file:{path}"))?;
            eprintln!("[slivar] wrote summary table to:{path}");
        }
        _ => eprintln!("{summary}"),
    }
    if n_candidates == 0 {
        eprintln!("[slvar compound-hets] WARNING!!! no variants had any of the requested fields; unable to call compound hets!");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trio() -> Kid {
        Kid { id: "kid".into(), i: 0, dad: Some(1), mom: Some(2) }
    }

    /// Diploid calls: the kid and parent views are the same.
    fn diploid(c: &[i8]) -> Classes {
        Classes { kid: c.to_vec(), parent: c.to_vec() }
    }

    fn check(kid: &Kid, a: &[i8], b: &[i8], allow: bool) -> bool {
        is_compound_het(kid, &diploid(a), &diploid(b), allow).unwrap()
    }

    // The first four tests are upstream's unit tests for this function.
    #[test]
    fn simple() {
        let kid = trio();
        assert!(check(&kid, &[1, 0, 1], &[1, 1, 0], false));
        assert!(!check(&kid, &[1, 0, 1], &[1, 0, 1], false));
        assert!(!check(&kid, &[1, 1, 1], &[1, 0, 1], false));
        assert!(!check(&kid, &[0, 0, 1], &[1, 1, 0], false));
    }

    #[test]
    fn with_denovo() {
        let kid = trio();
        // First is de novo, second is inherited.
        assert!(check(&kid, &[1, 0, 0], &[1, 1, 0], false));
        assert!(!check(&kid, &[1, 1, 0], &[1, 1, 0], false));
        assert!(check(&kid, &[1, 0, 1], &[1, 0, 0], false));
    }

    #[test]
    fn without_mom_and_dad() {
        let kid = Kid { id: "kid".into(), i: 0, dad: None, mom: None };
        assert!(check(&kid, &[1], &[1], true));
    }

    #[test]
    fn parents_not_in_the_vcf_need_allow_non_trios() {
        let kid = Kid { id: "kid".into(), i: 0, dad: None, mom: None };
        assert!(is_compound_het(&kid, &diploid(&[1]), &diploid(&[1]), false).is_err());
    }

    #[test]
    fn hemizygous_father_transmits_one_allele() {
        // Site a: dad `1` on X (kid view 2, parent view 1), mom 0/0, daughter 0/1.
        // Site b: dad `0`, mom 0/1, daughter 0/1. One variant from each parent.
        let kid = trio();
        let a = Classes { kid: vec![1, 2, 0], parent: vec![1, 1, 0] };
        let b = diploid(&[1, 0, 1]);
        assert!(is_compound_het(&kid, &a, &b, false).unwrap());
        // A diploid 1/1 father keeps upstream's rejection.
        assert!(!is_compound_het(&kid, &diploid(&[1, 2, 0]), &b, false).unwrap());
        // A hemizygous kid (class 2) is never compound-het, whatever the parents.
        let hemi_kid = Classes { kid: vec![2, 0, 1], parent: vec![1, 0, 1] };
        assert!(!is_compound_het(&kid, &hemi_kid, &b, false).unwrap());
        // De novo branch: one site from the hemizygous father, the other de novo.
        let dn = diploid(&[1, 0, 0]);
        assert!(is_compound_het(&kid, &a, &dn, false).unwrap());
        assert!(is_compound_het(&kid, &dn, &a, false).unwrap());
        // Both sites on the father's X: cis, not a pair.
        assert!(!is_compound_het(&kid, &a, &a, false).unwrap());
    }

    #[test]
    fn one_parent() {
        let kid = Kid { id: "kid".into(), i: 0, dad: Some(1), mom: None };
        assert!(check(&kid, &[1, 0], &[1, 1], true));
        assert!(check(&kid, &[1, 1], &[1, 0], true));
        assert!(!check(&kid, &[1, 1], &[1, 1], true));
        assert!(!check(&kid, &[1, 0], &[1, 0], true));
    }

    #[test]
    fn unknown_parent_genotypes_and_two_denovos() {
        let kid = trio();
        assert!(!check(&kid, &[1, -1, 1], &[1, 1, 0], false));
        assert!(!check(&kid, &[1, 0, 0], &[1, 0, 0], false));
        assert!(!check(&kid, &[1, 0, 2], &[1, 1, 0], false));
    }

    #[test]
    fn skip_list_gains_the_other_spelling() {
        let s = skip_impacts("Intron,splice_region_variant,synonymous,synonymous_variant");
        assert_eq!(s, vec!["intron", "splice_region_variant", "synonymous", "synonymous_variant", "intron_variant", "splice_region"]);
        assert_eq!(skip_impacts("NONE"), vec!["none", "none_variant"]);
    }

    #[test]
    fn kids_are_trio_children_or_childless_samples() {
        let ped = "f kid dad mom 1 2\nf dad 0 0 1 1\nf mom 0 0 2 1\nf solo 0 0 1 2\nf half dad 0 2 2\n";
        let vcf: Vec<String> = ["kid", "dad", "mom", "solo", "half"].iter().map(|s| s.to_string()).collect();
        let samples = ped::match_to_vcf(ped::parse_ped_str(ped).unwrap(), &vcf);
        let ids = |allow| select_kids(&samples, allow).into_iter().map(|k| k.id).collect::<Vec<_>>();
        assert_eq!(ids(false), vec!["kid"]);
        // Parents are left out on purpose; samples with one parent are kept.
        assert_eq!(ids(true), vec!["kid", "solo", "half"]);
    }
}
