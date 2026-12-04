//! Consequence ("impact") ordering and parsing of CSQ/BCSQ/ANN annotations.

use std::collections::HashMap;

const DEFAULT_ORDER: &str = include_str!("default-order.txt");

pub const IMPACTFUL_CUTOFF: &str = "IMPACTFUL_CUTOFF";
const GENIC_CUTOFF: &str = "genic_cutoff";

/// Value of `highest_impact_order` when a variant has no consequence field
/// (upstream writes `int32.high - 1`).
pub const NO_IMPACT_ORDER: i32 = i32::MAX - 1;

pub type ImpactOrder = HashMap<String, i32>;

/// Build the impact -> rank table from an order file: one impact per line,
/// most severe first, `#` comments, `_variant` suffixes dropped.
pub fn parse_order(text: &str) -> ImpactOrder {
    let mut order = ImpactOrder::new();
    for line in text.trim().split('\n') {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut name = line.to_ascii_lowercase().trim().to_string();
        if name == "impact_cutoff" || name == "impactful_cutoff" {
            name = IMPACTFUL_CUTOFF.to_string();
        }
        if let Some(stripped) = name.strip_suffix("_variant") {
            name = stripped.to_string();
        }
        let rank = order.len() as i32;
        order.insert(name, rank);
    }
    order
}

pub fn default_order() -> ImpactOrder {
    parse_order(DEFAULT_ORDER)
}

/// Column positions inside one `|`-separated consequence entry.
#[derive(Debug, Clone, PartialEq)]
pub struct GeneFields {
    pub csq_field: String,
    pub gene: usize,
    pub consequence: usize,
    pub transcript: usize,
    /// Upper-cased column names, exposed to expressions as `VCF.<field>`.
    pub columns: Vec<String>,
}

/// Parse the column names out of a CSQ/BCSQ/ANN header description.
/// Returns None when the description does not have the expected shape.
pub fn parse_description(description: &str) -> Option<Vec<String>> {
    let mut split = if description.contains("Format: '") { "Format: '" } else { "Format: " };
    if !description.contains(split) {
        split = ": '";
    }
    let after = description.split(split).nth(1)?;
    let body = after.split('\'').next()?;
    let cleaned = body.trim().trim_matches(['"', '\'']).replace(['[', ']', '\'', '*'], "");
    Some(cleaned.split('|').map(|c| c.trim().to_ascii_uppercase()).collect())
}

/// Locate the gene, consequence and transcript columns.
/// Ok(None): the description lacks a gene column, so the field is skipped.
pub fn gene_fields(csq_field: &str, description: &str) -> Result<Option<GeneFields>, String> {
    let Some(columns) = parse_description(description) else {
        return Ok(None);
    };
    let find = |names: &[&str]| names.iter().find_map(|n| columns.iter().position(|c| c == n));
    let Some(gene) = find(&["SYMBOL", "GENE", "GENE_NAME"]) else {
        return Ok(None);
    };
    let Some(consequence) = find(&["CONSEQUENCE", "ANNOTATION"]) else {
        return Err(format!("[slivar] unable to find consequence field in {csq_field}"));
    };
    let Some(transcript) = find(&["FEATURE", "TRANSCRIPT", "FEATURE_ID"]) else {
        return Err(format!("[slivar] unable to find transcript field in {csq_field}"));
    };
    Ok(Some(GeneFields { csq_field: csq_field.to_string(), gene, consequence, transcript, columns }))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Highest {
    pub impact: String,
    pub order: i32,
    pub impactful: bool,
    pub genic: bool,
}

/// The most severe consequence across all transcripts in a CSQ-style value.
/// Unknown impacts are reported through `warn` and ranked at the cutoff.
pub fn highest_impact(csqs: &str, fields: &GeneFields, order: &ImpactOrder, mut warn: impl FnMut(&str)) -> Highest {
    let mut best = Highest { impact: "unknown".into(), order: 99, impactful: false, genic: false };
    for transcript in csqs.split(',') {
        let Some(consequence) = transcript.split('|').nth(fields.consequence) else {
            continue;
        };
        for impact in consequence.split('&') {
            let mut impact = impact.to_ascii_lowercase();
            if let Some(stripped) = impact.strip_suffix("_variant") {
                impact = stripped.to_string();
            }
            let rank = match order.get(&impact) {
                Some(&r) => r,
                None => {
                    warn(&format!(
                        "warning: unknown impact \"{impact}\" from csq \"{transcript}\" please report the variant at https://github.com/brentp/slivar/issues"
                    ));
                    order.get(IMPACTFUL_CUTOFF).copied().unwrap_or(1)
                }
            };
            if rank < best.order {
                best.order = rank;
                best.impact = impact;
            }
        }
    }
    best.impactful = best.order < order.get(IMPACTFUL_CUTOFF).copied().unwrap_or(0);
    best.genic = best.order < order.get(GENIC_CUTOFF).copied().unwrap_or(0);
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    const BCSQ: &str = "Local consequence annotation from BCFtools/csq. Format: '[*]consequence|gene|transcript|biotype[|strand|amino_acid_change|dna_change]' or, for consequences of variants split across multiple sites, a pointer";
    const VEP: &str = "Consequence annotations from Ensembl VEP. Format: Allele|Consequence|IMPACT|SYMBOL|Gene|Feature_type|Feature|BIOTYPE";
    const SNPEFF: &str = "Functional annotations: 'Allele | Annotation | Annotation_Impact | Gene_Name | Gene_ID | Feature_Type | Feature_ID | Transcript_BioType' ";

    #[test]
    fn default_order_ranks_and_cutoffs() {
        let o = default_order();
        assert_eq!(o["transcript_ablation"], 0);
        assert!(o["missense"] < o[IMPACTFUL_CUTOFF]);
        assert!(o["synonymous"] > o[IMPACTFUL_CUTOFF]);
        assert!(o["synonymous"] < o[GENIC_CUTOFF]);
        assert!(o["intron"] > o[GENIC_CUTOFF]);
        // `_variant` suffixes are dropped and names are lower-cased.
        assert!(o.contains_key("5_prime_utr_premature_start_codon_gain"));
    }

    #[test]
    fn descriptions_from_the_three_annotators() {
        let b = gene_fields("BCSQ", BCSQ).unwrap().unwrap();
        assert_eq!((b.consequence, b.gene, b.transcript), (0, 1, 2));
        assert_eq!(b.columns[6], "DNA_CHANGE");
        let v = gene_fields("CSQ", VEP).unwrap().unwrap();
        assert_eq!((v.consequence, v.gene, v.transcript), (1, 3, 6));
        let s = gene_fields("ANN", SNPEFF).unwrap().unwrap();
        assert_eq!((s.consequence, s.gene, s.transcript), (1, 3, 6));
        assert_eq!(gene_fields("X", "no format here").unwrap(), None);
    }

    #[test]
    fn highest_impact_picks_most_severe_across_transcripts() {
        let o = default_order();
        let f = gene_fields("BCSQ", BCSQ).unwrap().unwrap();
        let h = highest_impact("synonymous|G|T1|pc,missense&splice_region|G|T2|pc", &f, &o, |_| panic!("no warning expected"));
        assert_eq!(h.impact, "missense");
        assert!(h.impactful && h.genic);
        let h = highest_impact("intron|G|T1|pc", &f, &o, |_| {});
        assert!(!h.impactful && !h.genic);
        let h = highest_impact("synonymous_variant|G|T1|pc", &f, &o, |_| {});
        assert!(!h.impactful && h.genic);
    }

    #[test]
    fn unknown_impact_warns_and_ranks_at_cutoff() {
        let o = default_order();
        let f = gene_fields("BCSQ", BCSQ).unwrap().unwrap();
        let mut warned = 0;
        let h = highest_impact("brand_new_effect|G|T1|pc", &f, &o, |_| warned += 1);
        assert_eq!(warned, 1);
        assert_eq!(h.order, o[IMPACTFUL_CUTOFF]);
        assert!(!h.impactful);
    }
}
