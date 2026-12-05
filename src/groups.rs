//! Group ("alias") files: named columns of samples for `--group-expr`.
//!
//! A line starting with `#` is a header naming the columns; following lines
//! are rows of sample ids. A header ending in `s` is plural: its cells hold a
//! comma-separated list and are exposed to expressions as an array.

use anyhow::{bail, Context, Result};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub header: Vec<String>,
    pub plural: Vec<bool>,
    /// rows -> columns -> sample positions (an empty cell is an empty list).
    pub rows: Vec<Vec<Vec<usize>>>,
}

pub fn parse_groups_str(text: &str, sample_ids: &[String]) -> Result<Vec<Group>> {
    let lookup: HashMap<&str, usize> = sample_ids.iter().enumerate().map(|(i, s)| (s.as_str(), i)).collect();
    let mut groups: Vec<Group> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches(['\n', '\r']);
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            let header: Vec<String> = line.trim_start_matches('#').split('\t').map(|h| h.trim().to_string()).collect();
            if header.iter().any(|h| h.is_empty()) {
                bail!("empty column name in group header: '{line}'");
            }
            let plural = header.iter().map(|h| h.to_ascii_lowercase().ends_with('s')).collect();
            groups.push(Group { header, plural, rows: Vec::new() });
            continue;
        }
        let Some(group) = groups.last_mut() else {
            bail!("unexpected line:{line} occurred before any header");
        };
        let cells: Vec<&str> = line.split('\t').collect();
        if cells.len() != group.header.len() {
            bail!(
                "unexpected number of samples for line:'{line}' with header:'{}'\nadd empty columns where needed",
                group.header.join("\t")
            );
        }
        let mut row = Vec::with_capacity(cells.len());
        for (i, cell) in cells.iter().enumerate() {
            let mut col = Vec::new();
            if !cell.is_empty() {
                for name in cell.split(',') {
                    match lookup.get(name) {
                        Some(&idx) => col.push(idx),
                        None => bail!("unknown sample {name} in line '{line}' for groups"),
                    }
                }
            }
            if col.len() > 1 && !group.plural[i] {
                let h = &group.header[i];
                bail!(
                    "got > 1 sample in line {line}, column {i}. either use a single sample or change header '{h}' to '{h}s' to indicate many samples in a single column"
                );
            }
            row.push(col);
        }
        group.rows.push(row);
    }
    Ok(groups)
}

pub fn parse_groups(path: &str, sample_ids: &[String]) -> Result<Vec<Group>> {
    let text = std::fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).with_context(|| format!("couldn't open group file: {path}"))?;
    parse_groups_str(&text, sample_ids).with_context(|| format!("while parsing group file: {path}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn file_without_header_is_an_error() {
        assert!(parse_groups_str("asdf\t123", &ids(&["asdf"])).is_err());
    }

    #[test]
    fn column_count_must_match_header() {
        assert!(parse_groups_str("#mom\tdad\tkid\na\tb", &ids(&["a", "b"])).is_err());
    }

    #[test]
    fn unknown_sample_is_an_error() {
        assert!(parse_groups_str("#kid\nzzz", &ids(&["a"])).is_err());
    }

    #[test]
    fn plural_columns_and_empty_cells() {
        let g = parse_groups_str("#normal\ttumors\nN1\tT1a,T1b\nN2\t\n", &ids(&["N1", "T1a", "T1b", "N2"])).unwrap();
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].plural, vec![false, true]);
        assert_eq!(g[0].rows[0], vec![vec![0], vec![1, 2]]);
        assert_eq!(g[0].rows[1], vec![vec![3], vec![]]);
    }

    #[test]
    fn many_samples_need_a_plural_header() {
        assert!(parse_groups_str("#kid\na,b", &ids(&["a", "b"])).is_err());
    }

    #[test]
    fn several_groups_in_one_file() {
        let g = parse_groups_str("#kid\tmom\na\tb\n\n#sibs\na,b\n", &ids(&["a", "b"])).unwrap();
        assert_eq!(g.len(), 2);
        assert_eq!(g[1].header, vec!["sibs"]);
    }
}
