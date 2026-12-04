//! Pedigree (.ped) parsing and matching of pedigree samples to VCF samples.
// Several fields are read only by the expression evaluator (milestone M2).
#![allow(dead_code)]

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

/// One row of a pedigree file. Parents are indices into the owning `Vec<Sample>`.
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
    /// Column index of this sample in the VCF, set by `match_to_vcf`.
    pub vcf_index: Option<usize>,
    pub dad: Option<usize>,
    pub mom: Option<usize>,
    pub kids: Vec<usize>,
}

fn is_missing_parent(id: &str) -> bool {
    matches!(id, "0" | "-9" | "" | ".")
}

/// Parse pedigree text: six whitespace-separated columns, `#` starts a comment line.
pub fn parse_ped_str(text: &str) -> Result<Vec<Sample>> {
    let mut samples = Vec::new();
    for (line_no, line) in text.lines().enumerate() {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 6 {
            bail!(
                "ped line {} has {} columns, expected at least 6: {line:?}",
                line_no + 1,
                cols.len()
            );
        }
        let sex = match cols[4].to_ascii_lowercase().as_str() {
            "1" | "male" => Sex::Male,
            "2" | "female" => Sex::Female,
            _ => Sex::Unknown,
        };
        let phenotype = cols[5].to_string();
        let affected = matches!(phenotype.to_ascii_lowercase().as_str(), "2" | "affected");
        samples.push(Sample {
            family_id: cols[0].to_string(),
            id: cols[1].to_string(),
            paternal_id: cols[2].to_string(),
            maternal_id: cols[3].to_string(),
            sex,
            phenotype,
            affected,
            vcf_index: None,
            dad: None,
            mom: None,
            kids: Vec::new(),
        });
    }
    link_relatives(&mut samples);
    Ok(samples)
}

pub fn parse_ped(path: &str) -> Result<Vec<Sample>> {
    let text = fs::read_to_string(path).with_context(|| format!("couldn't open ped file: {path}"))?;
    parse_ped_str(&text).with_context(|| format!("while parsing ped file: {path}"))
}

/// Resolve parent ids to indices (within the same family) and fill `kids`.
fn link_relatives(samples: &mut [Sample]) {
    let by_key: HashMap<(String, String), usize> = samples
        .iter()
        .enumerate()
        .map(|(i, s)| ((s.family_id.clone(), s.id.clone()), i))
        .collect();
    for i in 0..samples.len() {
        let fam = samples[i].family_id.clone();
        let dad_id = samples[i].paternal_id.clone();
        let mom_id = samples[i].maternal_id.clone();
        if !is_missing_parent(&dad_id) {
            if let Some(&d) = by_key.get(&(fam.clone(), dad_id)) {
                samples[i].dad = Some(d);
                samples[d].kids.push(i);
            }
        }
        if !is_missing_parent(&mom_id) {
            if let Some(&m) = by_key.get(&(fam, mom_id)) {
                samples[i].mom = Some(m);
                samples[m].kids.push(i);
            }
        }
    }
}

/// Keep only pedigree samples present in the VCF, record their column index,
/// and re-link relatives so indices stay valid.
pub fn match_to_vcf(samples: Vec<Sample>, vcf_samples: &[String]) -> Vec<Sample> {
    let position: HashMap<&str, usize> = vcf_samples
        .iter()
        .enumerate()
        .map(|(i, s)| (s.as_str(), i))
        .collect();
    let mut kept: Vec<Sample> = samples
        .into_iter()
        .filter_map(|mut s| {
            let idx = *position.get(s.id.as_str())?;
            s.vcf_index = Some(idx);
            s.dad = None;
            s.mom = None;
            s.kids.clear();
            Some(s)
        })
        .collect();
    kept.sort_by_key(|s| s.vcf_index);
    link_relatives(&mut kept);
    kept
}

/// Samples with no pedigree: one entry per VCF column.
pub fn from_vcf_samples(vcf_samples: &[String]) -> Vec<Sample> {
    vcf_samples
        .iter()
        .enumerate()
        .map(|(i, id)| Sample {
            family_id: id.clone(),
            id: id.clone(),
            paternal_id: "0".into(),
            maternal_id: "0".into(),
            sex: Sex::Unknown,
            phenotype: "0".into(),
            affected: false,
            vcf_index: Some(i),
            dad: None,
            mom: None,
            kids: Vec::new(),
        })
        .collect()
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
    }

    #[test]
    fn skips_comments_and_rejects_short_lines() {
        let s = parse_ped_str("#fam id dad mom sex pheno\nf a 0 0 2 1\n").unwrap();
        assert_eq!(s.len(), 1);
        assert!(parse_ped_str("f a 0 0\n").is_err());
    }

    #[test]
    fn matching_drops_samples_missing_from_vcf_and_relinks() {
        let s = parse_ped_str(TRIO).unwrap();
        // VCF has the kid and mom only, in a different order.
        let vcf = vec!["HG004".to_string(), "HG002".to_string()];
        let m = match_to_vcf(s, &vcf);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].id, "HG004");
        assert_eq!(m[1].id, "HG002");
        assert_eq!(m[1].mom, Some(0));
        assert_eq!(m[1].dad, None);
        assert_eq!(m[0].kids, vec![1]);
    }
}
