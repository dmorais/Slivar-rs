//! `duo-del`: find de novo deletions in parent-child duos from runs of SNPs
//! the parent did not transmit.

use crate::evaluator::{filter_names, record_gt_class_upstream};
use crate::expr_cmd::{read_maybe_gzipped, ExcludeRegions};
use crate::gnotate::Gnotater;
use crate::ped::{self, Sample};
use crate::vcfio::{FormatBuffer, VcfReader};
use anyhow::{bail, Context, Result};
use clap::Args;
use std::collections::HashSet;
use std::io::Write;

#[derive(Args, Debug)]
pub struct DuoDelArgs {
    /// required ped file describing the duos in the VCF
    #[arg(short = 'p', long)]
    pub ped: Option<String>,
    /// optional gnotate file to check for flagged variants to exclude
    #[arg(short = 'g', long)]
    pub gnotate: Option<String>,
    /// minimum number of variants required to define a region (use 1 to output all putative deletions)
    #[arg(short = 's', long = "min-sites", default_value_t = 3, allow_hyphen_values = true)]
    pub min_sites: i64,
    /// minimum size in base-pairs of a region
    #[arg(short = 'S', long = "min-size", default_value_t = 50, allow_hyphen_values = true)]
    pub min_size: i64,
    /// path to BED file of exclude regions e.g. (LCRs or self-chains)
    #[arg(short = 'x', long)]
    pub exclude: Option<String>,
    /// only output DEL calls for affected kids
    #[arg(short = 'a', long = "affected-only")]
    pub affected_only: bool,
    /// input SNP/indel VCF
    #[arg(default_value = "/dev/stdin")]
    pub vcf: String,
}

struct Duo {
    kid: usize,
    parent: usize,
    kid_id: String,
    parent_id: String,
}

/// What one site says about transmission from the parent to the kid.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Status {
    low_qual: bool,
    uninformative: bool,
    /// Opposite homozygotes: the parent's allele did not reach the kid.
    no: bool,
    kid_het: bool,
    parent_het: bool,
    parent_hom_alt: bool,
}

struct Site {
    start: i64,
    status: Status,
    /// Row of the depth table for this site.
    dps_i: usize,
}

/// A confident genotype: GQ of 20 or more, enough reads, and an allele
/// balance that fits the call. AD holds (REF, ALT) per sample.
fn hq(i: usize, gq: &[i32], ad: &[i32], alts: &[i8], min_dp: i32) -> bool {
    if gq[i] < 20 {
        return false;
    }
    let (r, a) = (ad[2 * i], ad[2 * i + 1]);
    if a.wrapping_add(r) < min_dp {
        return false;
    }
    // The ratio is single precision; the thresholds are compared in double
    // precision, as upstream does (so 7 of 10 reads is still a het).
    let ab = f64::from(a as f32 / (a as f32 + r as f32).max(1.0));
    match alts[i] {
        0 => ab < 0.01,
        1 => ab > 0.3 && ab < 0.7,
        2 => ab > 0.98,
        _ => false,
    }
}

fn transmit(duo: &Duo, gq: &[i32], ad: &[i32], alts: &[i8]) -> Status {
    let (k, p) = (alts[duo.kid], alts[duo.parent]);
    let mut s = Status { uninformative: k == -1 || p == -1, ..Status::default() };
    if !hq(duo.kid, gq, ad, alts, 9) || !hq(duo.parent, gq, ad, alts, 9) {
        s.low_qual = true;
    }
    s.parent_het = p == 1;
    s.parent_hom_alt = p == 2;
    if k == 1 {
        s.kid_het = true;
    } else if (k == 0 && p == 2) || (k == 2 && p == 0) {
        s.no = true;
    } else if (k == 0 && p == 0) || (k == 2 && p == 2) {
        s.uninformative = true;
    }
    s
}

/// One duo per (kid, parent) with both in the VCF: mother first.
fn duos(samples: &[Sample], affected_only: bool) -> Vec<Duo> {
    let mut out = Vec::new();
    for (i, s) in samples.iter().enumerate() {
        if affected_only && !s.affected {
            continue;
        }
        for parent in [s.mom, s.dad].into_iter().flatten() {
            out.push(Duo { kid: i, parent, kid_id: s.id.clone(), parent_id: samples[parent].id.clone() });
        }
    }
    out
}

/// Depth per site and sample, scaled by the sample's mean depth (over sites
/// where it has reads) and then by the site's mean over samples with reads.
fn normalize(dps: &[Vec<u16>]) -> Vec<Vec<f32>> {
    let Some(first) = dps.first() else { return Vec::new() };
    let n = first.len();
    // Running mean as Nim's RunningStat computes it.
    let mut means = vec![0f64; n];
    let mut counts = vec![0u64; n];
    for row in dps {
        for (j, &r) in row.iter().enumerate() {
            if r > 0 {
                counts[j] += 1;
                means[j] += (f64::from(r) - means[j]) / counts[j] as f64;
            }
        }
    }
    let means: Vec<f32> = means.iter().map(|&m| m.max(1.0) as f32).collect();
    dps.iter()
        .map(|row| {
            let mut out: Vec<f32> = row.iter().zip(&means).map(|(&r, &m)| f32::from(r) / m).collect();
            let (mut sum, mut with_reads) = (0f64, 0u32);
            for &v in &out {
                if v > 0.0 {
                    sum += f64::from(v);
                    with_reads += 1;
                }
            }
            let row_mean = (sum / f64::from(with_reads)) as f32;
            for v in &mut out {
                *v /= row_mean;
            }
            out
        })
        .collect()
}

/// Lower median; 1 for no values.
fn median(mut vals: Vec<f32>) -> f32 {
    if vals.is_empty() {
        return 1.0;
    }
    vals.sort_by(f32::total_cmp);
    vals[(vals.len() - 1) / 2]
}

/// Sites of a group must be within 25 informative sites and 200 kb of a member.
const INDEX_DISTANCE: usize = 25;
const GENOME_DISTANCE: i64 = 200_000;

/// Group confident non-transmitted sites into candidate deletions and print
/// those that pass. `sites` are one duo's informative sites on one chromosome.
fn cull(out: &mut dyn Write, chrom: &str, duo: &Duo, sites: &[Site], dps: &[Vec<f32>], min_sites: i64, min_size: i64) -> Result<()> {
    let seeds: Vec<usize> = (0..sites.len()).filter(|&i| !sites[i].status.low_qual && sites[i].status.no).collect();
    let mut used: HashSet<usize> = HashSet::new();
    for (j, &site) in seeds.iter().enumerate() {
        if !used.insert(site) {
            continue;
        }
        let mut group = vec![site];
        for &other in &seeds[j..] {
            if used.contains(&other) {
                continue;
            }
            let near = group.iter().any(|&g| g.abs_diff(other) <= INDEX_DISTANCE && (sites[g].start - sites[other].start).abs() < GENOME_DISTANCE);
            if near {
                group.push(other);
            }
        }
        let (first, last) = (group[0], group[group.len() - 1]);
        if (group.len() as i64) < min_sites || sites[last].start - sites[first].start < min_size {
            continue;
        }
        used.extend(group.iter().copied());

        // Sites inside the candidate, the last one excluded as upstream does.
        let (mut hq_kid_hets, mut kid_hets, mut hq_parent_hets, mut hq_parent_hom_alts) = (0u32, 0u32, 0u32, 0u32);
        for s in &sites[first..last] {
            let st = s.status;
            if st.kid_het {
                kid_hets += 1;
                if !st.low_qual {
                    hq_kid_hets += 1;
                }
            }
            if !st.low_qual {
                hq_parent_hets += u32::from(st.parent_het);
                hq_parent_hom_alts += u32::from(st.parent_hom_alt);
            }
        }
        // A deletion leaves the kid hemizygous: confident hets argue against it.
        if f64::from(hq_kid_hets) / group.len() as f64 > 0.1 {
            continue;
        }
        let kid_med = median(group.iter().map(|&g| dps[sites[g].dps_i][duo.kid]).collect());
        let parent_med = median(group.iter().map(|&g| dps[sites[g].dps_i][duo.parent]).collect());
        writeln!(
            out,
            "{chrom}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.3}\t{:.3}\t{hq_kid_hets}\t{kid_hets}\t{hq_parent_hets}\t{hq_parent_hom_alts}",
            sites[first].start,
            sites[last].start + 1,
            group.len(),
            last - first + 1,
            duo.kid_id,
            duo.parent_id,
            f64::from(kid_med),
            f64::from(parent_med),
        )?;
    }
    Ok(())
}

fn clamp16(v: i32) -> u16 {
    v.clamp(0, i32::from(u16::MAX)) as u16
}

pub fn run(args: &DuoDelArgs) -> Result<()> {
    let Some(ped_path) = args.ped.as_deref().filter(|p| !p.is_empty()) else {
        bail!("--ped is required");
    };
    let parsed = ped::parse_ped(ped_path)?;
    let mut reader = VcfReader::open(&args.vcf).map_err(|_| anyhow::anyhow!("couldn't open VCF"))?;
    let samples = ped::match_to_vcf(parsed, &reader.samples());
    let ids: Vec<&str> = samples.iter().map(|s| s.id.as_str()).collect();
    reader.set_samples(&ids)?;
    let duos = duos(&samples, args.affected_only);
    eprintln!("[slivar] found {} duos", duos.len());

    let mut gno = match args.gnotate.as_deref().filter(|g| !g.is_empty()) {
        Some(path) => {
            let g = Gnotater::open(path, true).map_err(|e| anyhow::anyhow!("couldn't open gnotate file at:{path}: {e:#}"))?;
            for line in g.header_lines() {
                reader.append_header_line(&line)?;
            }
            reader.sync()?;
            Some(g)
        }
        None => None,
    };
    let gno_flag = gno.as_ref().and_then(|g| g.names.first()).map(|n| format!("{n}_filter"));
    let exclude = match args.exclude.as_deref().filter(|x| !x.is_empty()) {
        Some(path) => Some(ExcludeRegions::parse(&read_maybe_gzipped(path)?)?),
        None => None,
    };

    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    writeln!(out, "#chrom\tstart\tstop\tn_supporting_sites\tn_total_sites\tkid_id\tparent_id\tkid_median_dp\tparent_median_dp\thq_kid_hets\tkid_hets\thq_parent_hets\thq_parent_hom_alts")?;

    let n_samples = samples.len();
    let mut sites: Vec<Vec<Site>> = duos.iter().map(|_| Vec::new()).collect();
    let mut dps: Vec<Vec<u16>> = Vec::new();
    let mut buffer = FormatBuffer::default();
    let mut last: Option<(u32, String)> = None;
    let mut rec = reader.empty_record();

    let flush = |out: &mut dyn Write, chrom: &str, sites: &mut Vec<Vec<Site>>, dps: &mut Vec<Vec<u16>>| -> Result<()> {
        let normalized = normalize(dps);
        for (duo, duo_sites) in duos.iter().zip(sites.iter_mut()) {
            cull(out, chrom, duo, duo_sites, &normalized, args.min_sites, args.min_size)?;
            duo_sites.clear();
        }
        dps.clear();
        Ok(())
    };

    while reader.read(&mut rec)? {
        let rid = rec.rid().context("variant without a contig")?;
        if last.as_ref().map(|(r, _)| *r) != Some(rid) {
            if let Some((_, chrom)) = &last {
                flush(&mut out, chrom, &mut sites, &mut dps)?;
            }
            let name = String::from_utf8_lossy(rec.header().rid2name(rid)?).into_owned();
            last = Some((rid, name));
        }
        let chrom = last.as_ref().map(|(_, c)| c.as_str()).unwrap_or_default();
        if matches!(chrom, "X" | "chrX" | "MT" | "chrM" | "chrMT") {
            continue;
        }
        if !matches!(filter_names(&rec).as_str(), "PASS" | "" | ".") {
            continue;
        }
        // Single-base substitutions only.
        {
            let alleles = rec.alleles();
            if alleles.len() != 2 || alleles[0].len() != 1 || alleles[1].len() != 1 {
                continue;
            }
        }
        let start = rec.pos();
        if exclude.as_ref().is_some_and(|x| x.overlaps(chrom, start, start + 1)) {
            continue;
        }
        let mut low_qual = false;
        if let (Some(g), Some(flag)) = (gno.as_mut(), gno_flag.as_deref()) {
            g.annotate(&mut rec)?;
            low_qual = crate::evaluator::has_flag(&rec, flag);
        }
        if let Ok(Some(mq)) = rec.info(b"MQ").float() {
            if mq.first().is_some_and(|&m| m < 10.0) {
                low_qual = true;
            }
        }
        let Some(gq) = buffer.integers(&rec, "GQ") else { bail!("GQ: int32 required to use this tool") };
        let Some(mut ad) = buffer.integers(&rec, "AD") else { bail!("AD: int32 required to use this tool") };
        for v in &mut ad {
            *v = (*v).max(0);
        }
        if ad.iter().map(|&v| i64::from(v)).sum::<i64>() == 0 {
            continue;
        }
        // Some incorrectly decomposed VCFs have more than two AD values.
        if ad.len() != 2 * n_samples || gq.len() != n_samples {
            continue;
        }
        dps.push((0..n_samples).map(|i| clamp16(ad[2 * i]).wrapping_add(clamp16(ad[2 * i + 1]))).collect());
        let alts = record_gt_class_upstream(&rec, &mut buffer);
        if alts.len() != n_samples {
            continue;
        }
        for (duo, duo_sites) in duos.iter().zip(sites.iter_mut()) {
            let mut status = transmit(duo, &gq, &ad, &alts);
            if status.uninformative {
                continue;
            }
            status.low_qual |= low_qual;
            duo_sites.push(Site { start, status, dps_i: dps.len() - 1 });
        }
    }
    if let Some((_, chrom)) = &last {
        flush(&mut out, chrom, &mut sites, &mut dps)?;
    }
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confident_genotypes_need_gq_depth_and_fitting_balance() {
        // (REF, ALT) per sample: hom-ref, het, hom-alt, het with skewed balance.
        let ad = [20, 0, 10, 10, 0, 20, 18, 2];
        let alts = [0i8, 1, 2, 1];
        let gq = [99, 99, 99, 99];
        assert!(hq(0, &gq, &ad, &alts, 9) && hq(1, &gq, &ad, &alts, 9) && hq(2, &gq, &ad, &alts, 9));
        assert!(!hq(3, &gq, &ad, &alts, 9));
        assert!(!hq(0, &[19, 99, 99, 99], &ad, &alts, 9));
        assert!(!hq(0, &gq, &ad, &alts, 21));
    }

    #[test]
    fn balances_exactly_on_a_threshold_are_confident() {
        // 3 of 10, 7 of 10, 1 of 100 and 49 of 50 ALT reads.
        let gq = [99, 99, 99, 99];
        let ad = [7, 3, 3, 7, 99, 1, 1, 49];
        let alts = [1i8, 1, 0, 2];
        for i in 0..4 {
            assert!(hq(i, &gq, &ad, &alts, 9), "sample {i}");
        }
    }

    #[test]
    fn opposite_homozygotes_are_non_transmission() {
        let duo = Duo { kid: 0, parent: 1, kid_id: "k".into(), parent_id: "p".into() };
        let gq = [99, 99];
        let s = transmit(&duo, &gq, &[20, 0, 0, 20], &[0, 2]);
        assert!(s.no && s.parent_hom_alt && !s.low_qual && !s.uninformative);
        let s = transmit(&duo, &gq, &[20, 0, 20, 0], &[0, 0]);
        assert!(s.uninformative);
        let s = transmit(&duo, &gq, &[10, 10, 20, 0], &[1, 0]);
        assert!(s.kid_het && !s.no);
        let s = transmit(&duo, &gq, &[10, 10, 20, 0], &[-1, 0]);
        assert!(s.uninformative);
    }

    #[test]
    fn median_is_the_lower_middle_value() {
        assert_eq!(median(vec![]), 1.0);
        assert_eq!(median(vec![3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(vec![4.0, 1.0, 3.0, 2.0]), 2.0);
    }

    #[test]
    fn normalization_removes_sample_and_site_effects() {
        // Sample 1 has twice the depth of sample 0 everywhere: all ratios are 1.
        let n = normalize(&[vec![10, 20], vec![30, 60]]);
        for row in &n {
            assert!((row[0] - 1.0).abs() < 1e-6 && (row[1] - 1.0).abs() < 1e-6);
        }
        // Half the expected depth in sample 0 at one site.
        let n = normalize(&[vec![10, 10], vec![10, 10], vec![5, 10]]);
        assert!(n[2][0] < n[2][1]);
    }

    #[test]
    fn a_run_of_non_transmitted_sites_is_reported() {
        let duo = Duo { kid: 0, parent: 1, kid_id: "kid".into(), parent_id: "mom".into() };
        let no = Status { no: true, ..Status::default() };
        let het = Status { kid_het: true, low_qual: true, ..Status::default() };
        let sites: Vec<Site> = [(100, no), (200, het), (300, no), (400, no)].iter().enumerate().map(|(i, &(start, status))| Site { start, status, dps_i: i }).collect();
        let dps = vec![vec![0.5f32, 1.0]; 4];
        let mut out = Vec::new();
        cull(&mut out, "1", &duo, &sites, &dps, 3, 50).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "1\t100\t401\t3\t4\tkid\tmom\t0.500\t1.000\t0\t1\t0\t0\n");
        let mut out = Vec::new();
        cull(&mut out, "1", &duo, &sites, &dps, 4, 50).unwrap();
        assert!(out.is_empty());
    }
}
