//! Pedigree (.ped) parsing and matching of pedigree samples to VCF samples.
//! Behaviour follows brentp/pedfile, which upstream slivar uses.

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::fs;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sex {
    Male,
    Female,
    Unknown,
}

impl Sex {
    /// The string exposed to expressions, as in upstream slivar.
    pub fn as_str(self) -> &'static str {
        match self {
            Sex::Male => "male",
            Sex::Female => "female",
            Sex::Unknown => "unknown",
        }
    }
}

/// One pedigree row. After `match_to_vcf`, the position of a sample in the
/// returned list equals its column in the (subsetted) VCF, and `dad`, `mom`
/// and `kids` are positions in that same list.
#[derive(Debug, Clone)]
pub struct Sample {
    pub family_id: String,
    pub id: String,
    pub paternal_id: String,
    pub maternal_id: String,
    pub sex: Sex,
    /// Raw phenotype column, kept as text because expressions can read it.
    pub phenotype: String,
    pub affected: bool,
    pub dad: Option<usize>,
    pub mom: Option<usize>,
    pub kids: Vec<usize>,
    /// Number of pedigree rows naming this sample as a parent, whether or
    /// not those children are in the VCF.
    pub ped_kids: usize,
}

impl Sample {
    /// A parent is "declared" when the pedigree names one, whether or not
    /// that parent has its own row or appears in the VCF.
    pub fn dad_declared(&self) -> bool {
        !is_missing_parent(&self.paternal_id)
    }

    pub fn mom_declared(&self) -> bool {
        !is_missing_parent(&self.maternal_id)
    }
}

fn is_missing_parent(id: &str) -> bool {
    matches!(id, "0" | "-9" | "" | ".")
}

/// Parse pedigree text: six columns, `#` starts a comment line.
pub fn parse_ped_str(text: &str) -> Result<Vec<Sample>> {
    let mut samples = Vec::new();
    for (line_no, line) in text.lines().enumerate() {
        let line = line.trim_end();
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        // pedfile splits on tabs only, so an empty parent column is a missing
        // parent. A line without tabs is split on spaces, which upstream rejects.
        let cols: Vec<&str> = if line.contains('\t') { line.trim().split('\t').collect() } else { line.split_whitespace().collect() };
        if cols.len() < 6 {
            bail!(
                "ped line {} has {} columns, expected at least 6: {line:?}",
                line_no + 1,
                cols.len()
            );
        }
        if cols[1] == cols[2] || cols[1] == cols[3] {
            bail!("sample {} has self as parent", cols[1]);
        }
        let sex = match cols[4].to_ascii_lowercase().as_str() {
            "1" | "male" => Sex::Male,
            "2" | "female" => Sex::Female,
            _ => Sex::Unknown,
        };
        let phenotype = cols[5].to_string();
        let affected = matches!(phenotype.to_ascii_lowercase().as_str(), "2" | "affected" | "yes");
        samples.push(Sample {
            family_id: cols[0].to_string(),
            id: cols[1].to_string(),
            paternal_id: cols[2].to_string(),
            maternal_id: cols[3].to_string(),
            sex,
            phenotype,
            affected,
            dad: None,
            mom: None,
            kids: Vec::new(),
            ped_kids: 0,
        });
    }
    link_relatives(&mut samples);
    Ok(samples)
}

pub fn parse_ped(path: &str) -> Result<Vec<Sample>> {
    // Ids that are not UTF-8 are accepted; the odd bytes are replaced.
    let text = fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).with_context(|| format!("couldn't open ped file: {path}"))?;
    parse_ped_str(&text).with_context(|| format!("while parsing ped file: {path}"))
}

/// Resolve parent ids to positions and fill `kids`. Parents are looked up by
/// sample id across the whole file, as pedfile does.
fn link_relatives(samples: &mut [Sample]) {
    let by_id: HashMap<String, usize> = samples.iter().enumerate().map(|(i, s)| (s.id.clone(), i)).collect();
    for s in samples.iter_mut() {
        s.dad = None;
        s.mom = None;
        s.kids.clear();
    }
    for i in 0..samples.len() {
        if let Some(&d) = by_id.get(&samples[i].paternal_id) {
            samples[i].dad = Some(d);
            samples[d].kids.push(i);
        }
        if let Some(&m) = by_id.get(&samples[i].maternal_id) {
            samples[i].mom = Some(m);
            samples[m].kids.push(i);
        }
    }
    for s in samples.iter_mut() {
        s.ped_kids = s.kids.len();
    }
}

/// Keep only pedigree samples present in the VCF, ordered as in the VCF, and
/// re-link relatives among the kept samples.
///
/// As in pedfile: when an id appears on several rows the last row wins, so
/// there is exactly one entry per VCF sample; `kids` follow pedigree-file
/// order, and a child listed on several rows appears once per row.
pub fn match_to_vcf(samples: Vec<Sample>, vcf_samples: &[String]) -> Vec<Sample> {
    let last_row: HashMap<&str, usize> = samples.iter().enumerate().map(|(i, s)| (s.id.as_str(), i)).collect();
    let mut kept: Vec<Sample> = vcf_samples.iter().filter_map(|id| last_row.get(id.as_str()).map(|&i| samples[i].clone())).collect();
    let position: HashMap<String, usize> = kept.iter().enumerate().map(|(i, s)| (s.id.clone(), i)).collect();
    for s in kept.iter_mut() {
        s.dad = position.get(&s.paternal_id).copied();
        s.mom = position.get(&s.maternal_id).copied();
        s.kids.clear();
        // `ped_kids` keeps the count from the whole pedigree.
    }
    for row in &samples {
        let Some(&kid) = position.get(&row.id) else { continue };
        if let Some(&d) = position.get(&row.paternal_id) {
            kept[d].kids.push(kid);
        }
        if let Some(&m) = position.get(&row.maternal_id) {
            kept[m].kids.push(kid);
        }
    }
    kept
}

/// Samples with no pedigree: one entry per VCF column.
pub fn from_vcf_samples(vcf_samples: &[String]) -> Vec<Sample> {
    vcf_samples
        .iter()
        .map(|id| Sample {
            family_id: String::new(),
            id: id.clone(),
            paternal_id: String::new(),
            maternal_id: String::new(),
            sex: Sex::Unknown,
            phenotype: String::new(),
            affected: false,
            dad: None,
            mom: None,
            kids: Vec::new(),
            ped_kids: 0,
        })
        .collect()
}

/// Samples whose mother and father are both present: the trios.
pub fn trio_kids(samples: &[Sample]) -> Vec<usize> {
    (0..samples.len()).filter(|&i| samples[i].dad.is_some() && samples[i].mom.is_some()).collect()
}

#[cfg(test)]
mod tab_tests {
    use super::*;

    #[test]
    fn empty_parent_columns_are_missing_parents() {
        let s = parse_ped_str("F\tmom\t\t\t2\t1\nF\tkid\t\tmom\t1\t2\n").unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s[1].mom, Some(0));
        assert_eq!(s[1].dad, None);
        assert!(!s[1].dad_declared());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRIO: &str = "ash\tHG002\tHG003\tHG004\t1\t2\nash\tHG003\t0\t0\t1\t0\nash\tHG004\t0\t0\t2\t0\n";

    #[test]
    fn parses_trio_and_links_relatives() {
        let s = parse_ped_str(TRIO).unwrap();
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].id, "HG002");
        assert_eq!(s[0].sex, Sex::Male);
        assert!(s[0].affected);
        assert_eq!(s[0].dad, Some(1));
        assert_eq!(s[0].mom, Some(2));
        assert_eq!(s[1].kids, vec![0]);
        assert_eq!(s[2].sex.as_str(), "female");
        assert!(!s[2].affected);
        assert_eq!(trio_kids(&s), vec![0]);
    }

    #[test]
    fn skips_comments_and_rejects_bad_lines() {
        let s = parse_ped_str("#fam id dad mom sex pheno\nf a 0 0 2 1\n").unwrap();
        assert_eq!(s.len(), 1);
        assert!(parse_ped_str("f a 0 0\n").is_err());
        assert!(parse_ped_str("f a a 0 1 1\n").is_err());
    }

    #[test]
    fn matching_drops_samples_missing_from_vcf_and_relinks() {
        let s = parse_ped_str(TRIO).unwrap();
        // VCF has the mom and kid only, in a different order from the ped.
        let vcf = vec!["HG004".to_string(), "HG002".to_string()];
        let m = match_to_vcf(s, &vcf);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].id, "HG004");
        assert_eq!(m[1].id, "HG002");
        assert_eq!(m[1].mom, Some(0));
        assert_eq!(m[1].dad, None);
        assert!(m[1].dad_declared());
        assert_eq!(m[0].kids, vec![1]);
        assert_eq!(m[0].ped_kids, 1);
        assert!(trio_kids(&m).is_empty());
    }

    #[test]
    fn duplicate_ids_keep_one_entry_per_vcf_sample() {
        // The same parents are listed under two families.
        let ped = "f1 kid dad mom 1 2\nf1 dad 0 0 1 1\nf1 mom 0 0 2 1\nf2 dad 0 0 1 1\nf2 mom 0 0 2 1\nf2 sib dad mom 2 1\n";
        let vcf: Vec<String> = ["kid", "dad", "mom", "sib"].iter().map(|s| s.to_string()).collect();
        let m = match_to_vcf(parse_ped_str(ped).unwrap(), &vcf);
        let ids: Vec<&str> = m.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["kid", "dad", "mom", "sib"]);
        assert_eq!(m[1].family_id, "f2", "the last row for an id wins");
        assert_eq!(trio_kids(&m), vec![0, 3]);
        assert_eq!(m[1].kids, vec![0, 3]);
    }

    #[test]
    fn kids_follow_pedigree_file_order() {
        let ped = "f sib dad mom 2 1\nf mom 0 0 2 1\nf kid dad mom 1 2\nf dad 0 0 1 1\n";
        let vcf: Vec<String> = ["kid", "dad", "mom", "sib"].iter().map(|s| s.to_string()).collect();
        let m = match_to_vcf(parse_ped_str(ped).unwrap(), &vcf);
        // VCF positions: kid 0, dad 1, mom 2, sib 3. The ped lists sib first.
        assert_eq!(m[1].kids, vec![3, 0]);
        assert_eq!(m[2].kids, vec![3, 0]);
    }
}
