//! gnotate: annotate variants with values (for example population allele
//! frequencies) stored in a compact zip archive, and build such archives.
//!
//! Archive layout, as written by upstream slivar:
//!   sli.var/chroms.txt                      one chromosome per line
//!   sli.var/fields.txt                      one annotation name per line
//!   sli.var/message.txt                     free text shown when opened
//!   sli.var/<chrom>/gnotate-variant.bin     sorted u64 keys (little endian)
//!   sli.var/<chrom>/gnotate-<name>.bin      one f32 per key, per field
//!   sli.var/<chrom>/long-alleles.txt        alleles too long for a key
//!
//! A key packs, from the low bits up: filter (2 bits), the alleles as 2 bits
//! per base (26), ALT length (4), REF length (4), position (28). Alleles
//! whose combined length exceeds 13 bases get a key with both lengths zero
//! and are resolved through long-alleles.txt.

use anyhow::{bail, Context, Result};
use rust_htslib::bcf::Record;
use std::cmp::Ordering;
use std::fs::File;
use std::io::Read;

pub const MAX_COMBINED_LEN: usize = 13;

/// Largest 0-based position a key can hold (28 bits).
pub const MAX_POSITION: u32 = 0x0fff_ffff;

/// Parse a value as upstream's reader does. `nan` becomes the NaN with the
/// sign bit set, which is what upstream's parser yields on x86-64 and what
/// then prints as `-nan` in an annotated VCF.
pub fn parse_value(text: &str) -> Option<f32> {
    let t = text.trim();
    if t.eq_ignore_ascii_case("nan") {
        return Some(f32::from_bits(0xffc0_0000));
    }
    t.parse().ok()
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Pfra {
    pub position: u32,
    pub filter: bool,
    pub reference: String,
    pub alternate: String,
}

impl Pfra {
    fn is_long(&self) -> bool {
        (self.reference.is_empty() && self.alternate.is_empty()) || self.reference.len() + self.alternate.len() > MAX_COMBINED_LEN
    }
}

fn base_code(b: u8) -> u64 {
    match b {
        b'A' => 0,
        b'C' => 1,
        b'G' => 2,
        // Upstream maps every other character, including T, N and lower
        // case, to 3.
        _ => 3,
    }
}

pub fn encode(position: u32, reference: &str, alternate: &str, filter: bool) -> u64 {
    let pos = u64::from(position) & 0x0fff_ffff;
    let flt = u64::from(filter);
    if reference.len() + alternate.len() > MAX_COMBINED_LEN {
        return (pos << 36) | flt;
    }
    let mut bases = 0u64;
    for &b in reference.as_bytes().iter().chain(alternate.as_bytes()) {
        bases = bases * 4 + base_code(b);
    }
    (pos << 36) | ((reference.len() as u64) << 32) | ((alternate.len() as u64) << 28) | ((bases & 0x03ff_ffff) << 2) | flt
}

fn key_position(key: u64) -> u32 {
    (key >> 36) as u32
}

pub fn decode(key: u64) -> Pfra {
    let mut out = Pfra { position: key_position(key), filter: key & 3 != 0, ..Default::default() };
    let rlen = ((key >> 32) & 15) as usize;
    let alen = ((key >> 28) & 15) as usize;
    if rlen == 0 {
        return out;
    }
    let mut bases = (key >> 2) & 0x03ff_ffff;
    let mut take = |n: usize| -> String {
        let mut chars = vec![b'A'; n];
        for slot in chars.iter_mut().rev() {
            *slot = b"ACGT"[(bases & 3) as usize];
            bases >>= 2;
        }
        String::from_utf8(chars).expect("ACGT")
    };
    out.alternate = take(alen);
    out.reference = take(rlen);
    out
}

/// Order used for long alleles: position, then reference (shorter first,
/// then alphabetical), then alternate likewise. The filter is ignored.
pub fn cmp_pfra(a: &Pfra, b: &Pfra) -> Ordering {
    a.position
        .cmp(&b.position)
        .then_with(|| a.reference.len().cmp(&b.reference.len()))
        .then_with(|| a.reference.cmp(&b.reference))
        .then_with(|| a.alternate.len().cmp(&b.alternate.len()))
        .then_with(|| a.alternate.cmp(&b.alternate))
}

/// Index of the key matching `q`, whatever the stored filter bit.
pub fn find(keys: &[u64], q: &Pfra) -> Option<usize> {
    if keys.is_empty() {
        return None;
    }
    let wanted = encode(q.position, &q.reference, &q.alternate, q.filter);
    let mut i = keys.partition_point(|&k| k < wanted).min(keys.len() - 1);
    // A key holds 28 bits of position. Like upstream, a query beyond that
    // range (268,435,455) never matches rather than matching a wrapped key.
    if key_position(keys[i]) != q.position {
        return None;
    }
    if keys[i] == wanted {
        return Some(i);
    }
    loop {
        let t = decode(keys[i]);
        if (q.is_long() && t.is_long()) || (q.reference == t.reference && q.alternate == t.alternate) {
            return Some(i);
        }
        i += 1;
        if i == keys.len() || key_position(keys[i]) != q.position {
            return None;
        }
    }
}

/// Chromosome names are stored without a `chr` prefix, and MT as M.
pub fn sanitize_chrom(c: &str) -> String {
    if c.len() == 1 {
        return c.to_string();
    }
    let stripped = if c.len() > 3 && c.starts_with("chr") { &c[3..] } else { c };
    if stripped == "MT" { "M".to_string() } else { stripped.to_string() }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Long {
    pub position: u32,
    pub reference: String,
    pub alternate: String,
    pub filter: bool,
    pub values: Vec<f32>,
}

fn cmp_long(a: &Long, position: u32, reference: &str, alternate: &str) -> Ordering {
    if a.position != position {
        return a.position.cmp(&position);
    }
    if a.reference != reference {
        return a.reference.len().cmp(&reference.len());
    }
    a.alternate.len().cmp(&alternate.len())
}

fn parse_long(line: &str) -> Result<Long> {
    let cols: Vec<&str> = line.splitn(5, '\t').collect();
    // Upstream aborts on a line without values; a record matching it would
    // otherwise be left without any annotation.
    if cols.len() < 5 {
        bail!("bad line:{line}");
    }
    let values = cols[4]
        .trim_end()
        .split('|')
        .map(|x| parse_value(x).with_context(|| format!("bad value '{x}' in line:{line}")))
        .collect::<Result<Vec<f32>>>()?;
    Ok(Long {
        position: cols[0].parse().with_context(|| format!("bad position in line:{line}"))?,
        reference: cols[1].to_string(),
        alternate: cols[2].to_string(),
        filter: cols[3].starts_with('t'),
        values,
    })
}

pub fn parse_longs(text: &str) -> Result<Vec<Long>> {
    let mut out = Vec::new();
    for (i, line) in text.split('\n').filter(|l| !l.is_empty()).enumerate() {
        if i == 0 && line.starts_with("position") {
            continue;
        }
        out.push(parse_long(line)?);
    }
    Ok(out)
}

/// Value written for a variant that is absent from the archive.
const MISSING_VALUE: f32 = -1.0;

pub struct Gnotater {
    path: String,
    zip: zip::ZipArchive<File>,
    pub names: Vec<String>,
    chroms: Vec<String>,
    /// Record contig id the loaded data belongs to.
    loaded_rid: Option<u32>,
    keys: Vec<u64>,
    /// One vector per field, parallel to `keys`.
    values: Vec<Vec<f32>>,
    longs: Vec<Long>,
}

impl Gnotater {
    pub fn open(path: &str, quiet: bool) -> Result<Self> {
        let opened = File::open(path).ok().and_then(|f| zip::ZipArchive::new(f).ok());
        let Some(zip) = opened else {
            bail!("error opening {path} for annotation\n[slivar] failed to open gnotate file. please check path");
        };
        let mut g = Gnotater { path: path.to_string(), zip, names: Vec::new(), chroms: Vec::new(), loaded_rid: None, keys: Vec::new(), values: Vec::new(), longs: Vec::new() };
        let lines = |text: String| -> Vec<String> { text.trim().split('\n').map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect() };
        g.chroms = lines(g.read_text("sli.var/chroms.txt")?);
        g.names = lines(g.read_text("sli.var/fields.txt")?);
        if !quiet {
            if let Ok(message) = g.read_text("sli.var/message.txt") {
                eprintln!("[slivar] message for {path}:");
                for l in message.trim().split('\n').filter(|l| !l.trim().is_empty()) {
                    eprintln!("   > {l}");
                }
            }
        }
        Ok(g)
    }

    fn read_bytes(&mut self, name: &str) -> Result<Vec<u8>> {
        let mut entry = self.zip.by_name(name).with_context(|| format!("{} has no entry {name}", self.path))?;
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).with_context(|| format!("couldn't read {name} from {}", self.path))?;
        Ok(bytes)
    }

    fn read_text(&mut self, name: &str) -> Result<String> {
        String::from_utf8(self.read_bytes(name)?).with_context(|| format!("{name} in {} is not text", self.path))
    }

    /// Refuse to annotate when the VCF already declares one of this
    /// archive's fields with another type: the values would be written under
    /// a header that contradicts them. `existing` maps INFO id to its Type.
    pub fn check_header(&self, existing: &[(String, String)]) -> Result<()> {
        for name in &self.names {
            for (id, wanted) in [(name.clone(), "Float"), (format!("{name}_filter"), "Flag")] {
                if let Some((_, ty)) = existing.iter().find(|(e, _)| *e == id) {
                    if ty != wanted {
                        bail!("couldn't get field:{id}: the VCF declares INFO/{id} as {ty}, but {} provides it as {wanted}", self.path);
                    }
                }
            }
        }
        Ok(())
    }

    /// INFO header lines for the fields this archive adds.
    pub fn header_lines(&self) -> Vec<String> {
        self.names
            .iter()
            .flat_map(|n| {
                [
                    format!("##INFO=<ID={n},Number=1,Type=Float,Description=\"field from from gnotate VCF\">"),
                    format!("##INFO=<ID={n}_filter,Number=0,Type=Flag,Description=\"non-passing flag in gnotate source VCF\">"),
                ]
            })
            .collect()
    }

    fn load(&mut self, chrom: &str) -> Result<()> {
        self.keys.clear();
        self.values.clear();
        self.longs.clear();
        let chrom = sanitize_chrom(chrom);
        if !self.chroms.contains(&chrom) {
            return Ok(());
        }
        let raw = self.read_bytes(&format!("sli.var/{chrom}/gnotate-variant.bin"))?;
        self.keys = raw.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().expect("8 bytes"))).collect();
        for name in self.names.clone() {
            let raw = self.read_bytes(&format!("sli.var/{chrom}/gnotate-{name}.bin"))?;
            let column: Vec<f32> = raw.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().expect("4 bytes"))).collect();
            if column.len() != self.keys.len() {
                bail!("{}: field {name} has {} values for {} variants on chromosome {chrom}", self.path, column.len(), self.keys.len());
            }
            self.values.push(column);
        }
        let text = self.read_text(&format!("sli.var/{chrom}/long-alleles.txt"))?;
        self.longs = parse_longs(&text)?;
        Ok(())
    }

    /// The values and filter flag stored for an allele, if present.
    pub fn lookup(&self, position: u32, reference: &str, alternate: &str) -> Option<(Vec<f32>, bool)> {
        let long_query = reference.len() + alternate.len() > MAX_COMBINED_LEN;
        let q = if long_query {
            Pfra { position, ..Default::default() }
        } else {
            Pfra { position, filter: false, reference: reference.to_string(), alternate: alternate.to_string() }
        };
        let i = find(&self.keys, &q)?;
        let stored = decode(self.keys[i]);
        if !stored.reference.is_empty() {
            return Some((self.values.iter().map(|column| column[i]).collect(), stored.filter));
        }
        // The key only says "a long allele exists here": find the exact one.
        let mut j = self.longs.partition_point(|l| cmp_long(l, position, reference, alternate) == Ordering::Less);
        while j < self.longs.len() {
            let l = &self.longs[j];
            if l.position != position {
                return None;
            }
            if l.reference == reference && l.alternate == alternate {
                return Some((l.values.clone(), l.filter));
            }
            j += 1;
        }
        None
    }

    /// Write this archive's values into the record's INFO. A variant that is
    /// absent gets -1 for every field.
    pub fn annotate(&mut self, rec: &mut Record) -> Result<()> {
        let rid = rec.rid();
        if rid != self.loaded_rid {
            let chrom = match rid {
                Some(r) => String::from_utf8_lossy(rec.header().rid2name(r)?).into_owned(),
                None => String::new(),
            };
            self.load(&chrom)?;
            self.loaded_rid = rid;
        }
        let alleles = rec.alleles();
        let reference = String::from_utf8_lossy(alleles[0]).into_owned();
        let alternate = alleles.get(1).map(|a| String::from_utf8_lossy(a).into_owned()).unwrap_or_else(|| ".".to_string());
        drop(alleles);
        let found = if self.keys.is_empty() { None } else { self.lookup(rec.pos() as u32, &reference, &alternate) };
        match found {
            None => {
                for name in &self.names {
                    rec.push_info_float(name.as_bytes(), &[MISSING_VALUE]).with_context(|| format!("couldn't set info of {name}"))?;
                }
            }
            Some((values, filtered)) => {
                for (name, value) in self.names.iter().zip(values) {
                    rec.push_info_float(name.as_bytes(), &[value]).with_context(|| format!("couldn't set info of {name}"))?;
                    if filtered {
                        rec.push_info_flag(format!("{name}_filter").as_bytes()).with_context(|| format!("couldn't set info flag {name}_filter"))?;
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_alleles_set_the_flag_and_keep_position_and_filter() {
        let v = encode(1232434, "AAAAAAAAAAAAAAAAA", "TTTTTTTTTTTTTTTTTTT", false);
        assert!(v > 0);
        assert_eq!(v >> 36, 1232434);
        assert_eq!((v >> 32) & 15, 0);
        assert_eq!(v & 3, 0);
        let d = decode(encode(1232434, "AAAAAAAAAAAAAAAAA", "TTTTTTTTTTTTTTTTTTT", true));
        assert_eq!(d, Pfra { position: 1232434, filter: true, reference: String::new(), alternate: String::new() });
    }

    #[test]
    fn encode_decode_round_trip() {
        let d = decode(encode(122434, "AAAAAA", "TTTT", true));
        assert_eq!(d, Pfra { position: 122434, filter: true, reference: "AAAAAA".into(), alternate: "TTTT".into() });
        let d = decode(encode(7, "ACGT", "GATTACA", false));
        assert_eq!((d.reference.as_str(), d.alternate.as_str()), ("ACGT", "GATTACA"));
        // 13 bases is the limit for an exact key.
        assert_eq!(decode(encode(7, "AAAAAAAAAA", "AAA", false)).reference.len(), 10);
        assert!(decode(encode(7, "AAAAAAAAAA", "AAAA", false)).reference.is_empty());
    }

    #[test]
    fn keys_match_values_written_by_upstream() {
        // Decoded from tests/data/gnotate/upstream-multi.zip, chromosome 1.
        assert_eq!(encode(99, "A", "G", false), (99u64 << 36) | (1 << 32) | (1 << 28) | (2 << 2));
        assert_eq!(encode(99, "A", "T", true), (99u64 << 36) | (1 << 32) | (1 << 28) | (3 << 2) | 1);
        assert_eq!(encode(199, "AT", "A", false), (199u64 << 36) | (2 << 32) | (1 << 28) | (12 << 2));
        // N and symbolic alleles encode as T.
        assert_eq!(encode(499, "N", "A", false), (499u64 << 36) | (1 << 32) | (1 << 28) | (12 << 2));
        assert_eq!(encode(699, "A", "<DEL>", false), (699u64 << 36) | (1 << 32) | (5 << 28) | (1023 << 2));
    }

    #[test]
    fn ordering() {
        let long = encode(1232434, "A", "TTTTTTTTTTTTTTTTTTT", false);
        let short = encode(1232434, "A", "T", false);
        assert!(long < short);
        assert_eq!(cmp_pfra(&decode(short), &decode(short)), Ordering::Equal);
    }

    #[test]
    fn find_exact_and_with_a_different_filter() {
        let mut keys = vec![
            encode(123, "A", "T", true),
            encode(123, "A", "CTTT", true),
            encode(123, "G", "T", true),
            encode(123, "A", "G", true),
            encode(124, "A", "T", true),
            encode(123, "A", "TTTTTTTTTTTTTTTTTTT", true),
        ];
        keys.sort_unstable();
        for &k in &keys {
            let stored = decode(k);
            assert_eq!(decode(keys[find(&keys, &stored).unwrap()]), stored);
            // A query never knows the filter: it must still find the key.
            let query = Pfra { filter: false, ..stored.clone() };
            assert_eq!(decode(keys[find(&keys, &query).unwrap()]), stored);
        }
        assert_eq!(find(&keys, &Pfra { position: 123, reference: "C".into(), alternate: "T".into(), filter: false }), None);
        assert_eq!(find(&keys, &Pfra { position: 500, reference: "A".into(), alternate: "T".into(), filter: false }), None);
        assert_eq!(find(&[], &Pfra::default()), None);
    }

    #[test]
    fn chromosome_names_are_normalised() {
        assert_eq!(sanitize_chrom("chr1"), "1");
        assert_eq!(sanitize_chrom("chrMT"), "M");
        assert_eq!(sanitize_chrom("MT"), "M");
        assert_eq!(sanitize_chrom("X"), "X");
        assert_eq!(sanitize_chrom("chr"), "chr");
    }

    #[test]
    fn long_allele_lines_parse() {
        let text = "position\treference\talternate\tfilter\tAF|AC\n299\tG\tCCCCCCCCCCCCCCCC\tfalse\t0.5|20.0\n299\tG\tCCCCCCCCCCCCCCCCG\ttrue\t0.0625|nan\n";
        let longs = parse_longs(text).unwrap();
        assert_eq!(longs.len(), 2);
        assert_eq!(longs[0].values, vec![0.5, 20.0]);
        assert!(longs[1].filter && longs[1].values[1].is_nan());
        // `nan` carries the sign bit, as upstream's parser produces.
        assert_eq!(longs[1].values[1].to_bits(), 0xffc0_0000);
        assert!(parse_longs("1\tA\n").is_err());
        assert!(parse_longs("299\tG\tCCCCCCCCCCCCCCCC\tfalse\n").is_err(), "a line without values is an error");
        assert!(parse_longs("299\tG\tCCCCCCCCCCCCCCCC\tfalse\tabc\n").is_err());
        assert!(parse_longs("").unwrap().is_empty());
    }
}
