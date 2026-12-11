//! Binds the expression engine to VCF records. Values are decoded from the
//! record only when an expression asks for them, then cached for the variant.

use crate::engine::interp::{Engine, Host};
use crate::engine::ir::Program;
use crate::engine::value::{err, HostObj, JsError, JsResult, Value};
use crate::vcfio::FormatBuffer;
use crate::gnotate::Gnotater;
use crate::groups::Group;
use crate::impact::{self, GeneFields, ImpactOrder};
use crate::ped::{self, Sample};
use anyhow::{bail, Result};
use rust_htslib::bcf::Record;
use rust_htslib::htslib;

pub struct NamedExpr {
    pub name: String,
    pub program: Program,
}

/// One result of evaluating a variant, mirroring upstream's `exResult`.
pub struct ExResult {
    pub name: String,
    pub samples: Vec<String>,
    /// True for the family-expression case where a family passed but has no
    /// affected member: the family id is reported and nothing is counted.
    pub family_only: bool,
}

struct FmtField {
    name: String,
    ty: u32,
}

/// One FORMAT field decoded for all samples: `n` values per sample, padded.
/// Missing values and padding keep htslib's sentinels, which upstream passes
/// to expressions as ordinary numbers.
enum Column {
    Int { n: usize, data: Vec<i32> },
    Float { n: usize, data: Vec<f32> },
    Str(Vec<String>),
}

/// Relatives exposed on a sample. Upstream stops assigning attributes at the
/// first declared parent that is absent from the VCF, so a sample can lack
/// `mom` and `kids` because its father is missing. This mirrors that.
struct Relatives {
    dad: Option<usize>,
    mom: Option<usize>,
    kids: Option<Value>,
}

/// Data fixed for the whole run.
struct Shared {
    samples: Vec<Sample>,
    relatives: Vec<Relatives>,
    gene_fields: Vec<GeneFields>,
    vcf_columns: Vec<(String, Value)>,
    impact_order: ImpactOrder,
    allow_fmt_strings: bool,
    strict: bool,
}

/// Data recomputed for each variant.
#[derive(Default)]
struct PerVariant {
    /// Decoded GT allele values (0 = REF, -1 = missing, `GT_PAD` for the
    /// padding of a shorter call), `width` per sample.
    gt: Vec<i32>,
    /// Alleles stored per sample in the GT field: the largest ploidy of the record.
    width: usize,
    /// Number of alternate alleles per sample; -1 when unknown.
    alts: Vec<i8>,
    /// Alleles per sample's call (1 for a haploid call, 2 for a diploid one,
    /// `./.` included); the padding of a haploid call in a diploid field is
    /// not counted.
    ploidy: Vec<u8>,
    counts: [usize; 4],
    /// Alternate alleles and alleles summed over the samples whose genotype
    /// class is 0, 1 or 2; `aaf` is their ratio.
    alt_alleles: usize,
    all_alleles: usize,
    fmt: Vec<FmtField>,
    /// AB computed from AD (upstream prefers it over an AB field that follows AD).
    computed_ab: Option<Vec<f32>>,
    columns: Vec<(String, Column)>,
    /// Values layered over the record's INFO: expression results and impact
    /// fields. `None` hides a name.
    info_overrides: Vec<(String, Option<Value>)>,
    /// Arrays already handed to expressions for this variant. Reading the
    /// same attribute twice must yield the same array object, as upstream
    /// does: `INFO.AF == INFO.AF` is true only for the identical array.
    arrays: Vec<(HostObj, String, Value)>,
    buffer: FormatBuffer,
}

/// htslib's end-of-vector marker: it pads a call that has fewer alleles than
/// the widest call of the record (a haploid `1` next to a diploid `0/1`).
pub const GT_PAD: i32 = i32::MIN + 1;

/// Decode one raw GT entry. The padding of a shorter call keeps htslib's
/// marker (`GT_PAD`).
fn allele_value(raw: i32) -> i32 {
    if raw == GT_PAD {
        return raw;
    }
    (raw >> 1) - 1
}

/// The alleles a sample actually has at a site: its slice of the GT field
/// without the padding. Only the padding is dropped, not missing alleles
/// (`.`), so `./.` keeps two alleles and `.` keeps one.
fn call_alleles(g: &[i32]) -> &[i32] {
    let n = g.iter().position(|&a| a == GT_PAD).unwrap_or(g.len());
    &g[..n]
}

/// A sample's genotype at one site. `alts` is upstream's genotype class:
/// 0 hom-ref, 1 het, 2 hom-alt, -1 unknown (and the sum of allele indices
/// for other calls, as upstream). A hemizygous alternate is 2, the class a
/// `bcftools +fixploidy -f 2` call would get, so `alts == 2` keeps its
/// meaning in expressions; `ploidy` tells it from a diploid `1/1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SampleGt {
    pub alts: i8,
    /// Number of alleles in the call, `.` counting: 1 for a haploid call, 2 for a diploid one.
    pub ploidy: u8,
    /// The first allele of the call (0 REF, 1 first ALT, ...; -1 missing):
    /// which ALT a hemizygous call carries, since `alts` is 2 for any of them.
    pub first: i32,
}

impl SampleGt {
    /// The sample has a single, called allele here: a male on X or Y outside
    /// the pseudoautosomal regions, or a mitochondrial call. Decided from the
    /// GT alone, not from the pedigree sex or the region.
    pub fn hemi(self) -> bool {
        self.ploidy == 1 && self.alts >= 0
    }
    pub fn hom_ref(self) -> bool {
        self.alts == 0
    }
    pub fn het(self) -> bool {
        self.alts == 1
    }
    pub fn hom_alt(self) -> bool {
        self.alts == 2
    }
    pub fn unknown(self) -> bool {
        !(0..=2).contains(&self.alts)
    }
    /// Alternate alleles this call contributes to `variant.aaf`: upstream's
    /// index sum, capped at the number of alleles, so a hemizygous alternate
    /// contributes 1.
    pub fn alt_alleles(self) -> usize {
        if self.alts < 0 {
            return 0;
        }
        (self.alts as usize).min(usize::from(self.ploidy))
    }
}

/// Decode a sample's slice of the GT field.
fn sample_gt(g: &[i32]) -> SampleGt {
    let alleles = call_alleles(g);
    let mut alts = genotype_alts(alleles);
    if alleles.len() == 1 && alts >= 1 {
        // A haploid alternate, whichever ALT it is: hom-alt class.
        alts = 2;
    }
    SampleGt { alts, ploidy: alleles.len().min(u8::MAX as usize) as u8, first: alleles.first().copied().unwrap_or(-1) }
}

/// Number of alternate alleles in a genotype, following hts-nim's `alts`
/// for the alleles a sample has (see `call_alleles`).
fn genotype_alts(g: &[i32]) -> i8 {
    if g.len() == 2 {
        let (g0, g1) = (g[0], g[1]);
        if g0 >= 0 && g1 >= 0 {
            return (g0 + g1) as i8;
        }
        if (g0 == -1 && g1 == -1) || g1 < -1 {
            return -1;
        }
        if g0 <= -1 {
            return g1 as i8;
        }
        if g1 <= -1 {
            return g0 as i8;
        }
    }
    if g.len() == 1 && g[0] <= -1 {
        return -1;
    }
    let known: Vec<i32> = g.iter().copied().filter(|&v| v >= 0).collect();
    if known.is_empty() { -1 } else { known.iter().sum::<i32>() as i8 }
}

/// Name of a header dictionary id (INFO, FILTER and FORMAT keys share one
/// dictionary). htslib can add ids while parsing, for tags the header does
/// not declare, so names are looked up live and never cached.
fn id_name(rec: &Record, id: i32) -> Option<std::borrow::Cow<'_, str>> {
    // SAFETY: the record's header outlives the record borrow; the id
    // dictionary holds `n[BCF_DT_ID]` entries with NUL-terminated keys, and
    // the index is checked against that length.
    unsafe {
        let hdr = &*rec.header().as_ptr();
        if id < 0 || id >= hdr.n[htslib::BCF_DT_ID as usize] {
            return None;
        }
        let pair = &*hdr.id[htslib::BCF_DT_ID as usize].add(id as usize);
        if pair.key.is_null() {
            return None;
        }
        // Names that are not UTF-8 are kept, with the odd bytes replaced.
        Some(std::ffi::CStr::from_ptr(pair.key).to_string_lossy())
    }
}

/// True when the header declares this INFO id as a Flag. A flag added to a
/// record in memory is stored differently from one parsed from a file, so the
/// stored type cannot be trusted for flags; the header can.
fn info_is_flag(rec: &Record, id: i32) -> bool {
    // SAFETY: as in `id_name`; `val` is checked for null before use.
    unsafe {
        let hdr = &*rec.header().as_ptr();
        if id < 0 || id >= hdr.n[htslib::BCF_DT_ID as usize] {
            return false;
        }
        let pair = &*hdr.id[htslib::BCF_DT_ID as usize].add(id as usize);
        if pair.val.is_null() {
            return false;
        }
        // htslib packs the declared Type into bits 4..8 of the INFO word.
        let word = (*pair.val).info[htslib::BCF_HL_INFO as usize];
        (word & 0xf) != 0xf && ((word >> 4) & 0xf) == u64::from(htslib::BCF_HT_FLAG)
    }
}

/// True when the header declares exactly one value for this INFO id.
fn info_number_is_one(rec: &Record, id: i32) -> bool {
    // SAFETY: as in `id_name`; `val` is checked for null before use.
    unsafe {
        let hdr = &*rec.header().as_ptr();
        if id < 0 || id >= hdr.n[htslib::BCF_DT_ID as usize] {
            return false;
        }
        let pair = &*hdr.id[htslib::BCF_DT_ID as usize].add(id as usize);
        if pair.val.is_null() {
            return false;
        }
        // htslib packs the declared Number into bits 12..32 of the INFO word.
        (((*pair.val).info[htslib::BCF_HL_INFO as usize] >> 12) & 0xfffff) == 1
    }
}

fn unpack(rec: &Record) {
    // SAFETY: `rec.inner` is a valid record; unpacking is idempotent.
    unsafe {
        htslib::bcf_unpack(rec.inner, htslib::BCF_UN_ALL as i32);
    }
}

fn raw_fmt_fields(rec: &Record) -> Vec<FmtField> {
    unpack(rec);
    // SAFETY: after unpacking, `d.fmt` holds `n_fmt` initialised entries.
    unsafe {
        let b = &*rec.inner;
        (0..b.n_fmt() as usize)
            .filter_map(|i| {
                let f = &*b.d.fmt.add(i);
                if f.p.is_null() {
                    return None;
                }
                Some(FmtField { name: id_name(rec, f.id)?.to_string(), ty: f.type_ as u32 })
            })
            .collect()
    }
}

struct RawInfo {
    ty: u32,
    scalar: bool,
    flag: bool,
    text: Option<String>,
}

fn raw_info_field(rec: &Record, wanted: &str) -> Option<RawInfo> {
    unpack(rec);
    // SAFETY: after unpacking, `d.info` holds `n_info` initialised entries;
    // an entry with a null `vptr` was removed and is skipped.
    unsafe {
        let b = &*rec.inner;
        for i in 0..b.n_info() as usize {
            let f = &*b.d.info.add(i);
            if f.vptr.is_null() || id_name(rec, f.key).as_deref() != Some(wanted) {
                continue;
            }
            let ty = f.type_ as u32;
            let len = f.len.max(0) as usize;
            let text = (ty == htslib::BCF_BT_CHAR).then(|| {
                let bytes = std::slice::from_raw_parts(f.vptr, len);
                let end = bytes.iter().position(|&c| c == 0).unwrap_or(len);
                String::from_utf8_lossy(&bytes[..end]).into_owned()
            });
            return Some(RawInfo { ty, scalar: info_number_is_one(rec, f.key), flag: info_is_flag(rec, f.key), text });
        }
    }
    None
}

/// The whole value of a String INFO field, or None when absent.
pub fn info_string(rec: &Record, name: &str) -> Option<String> {
    match raw_info_field(rec, name) {
        Some(RawInfo { flag: false, text: Some(text), .. }) => Some(text),
        _ => None,
    }
}

/// True when the INFO flag is set. As in hts-nim, an entry written with a
/// value (`DB=1`) does not count.
pub fn has_flag(rec: &Record, name: &str) -> bool {
    let Ok(tag) = std::ffi::CString::new(name) else { return false };
    unpack(rec);
    // SAFETY: header and record pointers are valid; the result is checked for null.
    unsafe {
        let info = rust_htslib::htslib::bcf_get_info(rec.header().as_ptr(), rec.inner, tag.as_ptr());
        !info.is_null() && (*info).len == 0
    }
}

/// Genotype of every sample of a record; empty when the record has no GT.
pub fn record_genotypes(rec: &Record, buffer: &mut FormatBuffer) -> Vec<SampleGt> {
    let n_samples = rec.sample_count() as usize;
    if n_samples == 0 {
        return Vec::new();
    }
    match buffer.integers(rec, "GT") {
        Some(raw) if raw.len() >= n_samples => {
            let width = raw.len() / n_samples;
            let decoded: Vec<i32> = raw.iter().map(|&a| allele_value(a)).collect();
            decoded.chunks(width).map(sample_gt).collect()
        }
        _ => Vec::new(),
    }
}

/// Genotype class per sample (`SampleGt::alts`) for `tsv`: a hemizygous
/// alternate is 2. Empty when the record has no GT.
pub fn record_gt_class(rec: &Record, buffer: &mut FormatBuffer) -> Vec<i8> {
    record_genotypes(rec, buffer).iter().map(|g| g.alts).collect()
}

/// Genotype class per sample as upstream reads it, padding included: a
/// haploid call padded to two alleles is unknown, and a haploid `1` is het
/// when every call is haploid or when the record has a call with more than
/// two alleles. Kept for `duo-del` and `ddc`, whose results then stay those
/// of upstream and of slivar-rs 0.1.0.
pub fn record_gt_class_upstream(rec: &Record, buffer: &mut FormatBuffer) -> Vec<i8> {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let n_samples = rec.sample_count() as usize;
    if n_samples == 0 {
        return Vec::new();
    }
    match buffer.integers(rec, "GT") {
        Some(raw) if raw.len() >= n_samples => {
            let width = raw.len() / n_samples;
            let decoded: Vec<i32> = raw.iter().map(|&a| allele_value(a)).collect();
            // A called haploid allele padded to two: upstream reads it as unknown.
            if width == 2 && !WARNED.load(std::sync::atomic::Ordering::Relaxed) && decoded.chunks(2).any(|g| g[0] >= 0 && g[1] == GT_PAD) {
                WARNED.store(true, std::sync::atomic::Ordering::Relaxed);
                let chrom = rec.rid().and_then(|r| rec.header().rid2name(r).ok()).map(|c| String::from_utf8_lossy(c).into_owned()).unwrap_or_default();
                eprintln!(
                    "[slivar] warning: haploid calls next to diploid ones (first at {chrom}:{}) are read as unknown by duo-del and ddc, as upstream does; expr, tsv and compound-hets read them as hemizygous",
                    rec.pos() + 1
                );
            }
            decoded.chunks(width).map(genotype_alts).collect()
        }
        _ => Vec::new(),
    }
}

pub fn filter_names(rec: &Record) -> String {
    unpack(rec);
    // SAFETY: after unpacking, `d.flt` holds `n_flt` filter ids.
    unsafe {
        let b = &*rec.inner;
        let n = b.d.n_flt.max(0) as usize;
        if n == 0 {
            return "PASS".to_string();
        }
        (0..n).map(|i| id_name(rec, *b.d.flt.add(i)).map_or_else(|| ".".to_string(), |n| n.into_owned())).collect::<Vec<_>>().join(";")
    }
}

fn is_int(ty: u32) -> bool {
    matches!(ty, htslib::BCF_BT_INT8 | htslib::BCF_BT_INT16 | htslib::BCF_BT_INT32)
}

/// A number when `scalar`, otherwise an array, whatever the count of values.
fn nums<T: Copy + Into<f64>>(values: &[T], scalar: bool) -> Value {
    match (scalar, values.first()) {
        (true, Some(&v)) => Value::Num(v.into()),
        _ => Value::array(values.iter().map(|&v| Value::Num(v.into())).collect()),
    }
}

struct VariantHost<'a> {
    rec: &'a Record,
    shared: &'a Shared,
    pv: &'a mut PerVariant,
}

impl VariantHost<'_> {
    fn column(&mut self, name: &str) -> Option<&Column> {
        if let Some(i) = self.pv.columns.iter().position(|(n, _)| n == name) {
            return Some(&self.pv.columns[i].1);
        }
        let ty = self.pv.fmt.iter().find(|f| f.name == name)?.ty;
        let n_samples = self.rec.sample_count() as usize;
        if n_samples == 0 {
            return None;
        }
        let column = if is_int(ty) {
            let data = self.pv.buffer.integers(self.rec, name)?;
            Column::Int { n: data.len() / n_samples, data }
        } else if ty == htslib::BCF_BT_FLOAT {
            let data = self.pv.buffer.floats(self.rec, name)?;
            Column::Float { n: data.len() / n_samples, data }
        } else if ty == htslib::BCF_BT_CHAR {
            if !self.shared.allow_fmt_strings {
                return None;
            }
            Column::Str(self.pv.buffer.strings(self.rec, name, n_samples)?)
        } else {
            return None;
        };
        self.pv.columns.push((name.to_string(), column));
        self.pv.columns.last().map(|(_, c)| c)
    }

    fn sample_attr(&mut self, i: usize, name: &str) -> JsResult<Option<Value>> {
        let shared = self.shared;
        let s = &shared.samples[i];
        let rel = &shared.relatives[i];
        let has_gt = !self.pv.alts.is_empty();
        let alt = self.pv.alts.get(i).copied().unwrap_or(-1);
        let gt = SampleGt { alts: alt, ploidy: self.pv.ploidy.get(i).copied().unwrap_or(0), first: -1 };
        Ok(Some(match name {
            "affected" => Value::Bool(s.affected),
            "phenotype" => Value::str(&s.phenotype),
            "sex" => Value::str(s.sex.as_str()),
            "id" => Value::str(&s.id),
            "dad" => match rel.dad {
                Some(d) => Value::Host(HostObj::Sample(d as u32)),
                None => return Ok(None),
            },
            "mom" => match rel.mom {
                Some(m) => Value::Host(HostObj::Sample(m as u32)),
                None => return Ok(None),
            },
            "kids" => match &rel.kids {
                Some(k) => k.clone(),
                None => return Ok(None),
            },
            "hom_ref" if has_gt => Value::Bool(gt.hom_ref()),
            "het" if has_gt => Value::Bool(gt.het()),
            "hom_alt" if has_gt => Value::Bool(gt.hom_alt()),
            "unknown" if has_gt => Value::Bool(gt.unknown()),
            "alts" if has_gt => Value::Num(f64::from(alt)),
            "hemi" if has_gt => Value::Bool(gt.hemi()),
            "ploidy" if has_gt => Value::Num(f64::from(gt.ploidy)),
            "GT" if self.pv.width > 0 => {
                let p = self.pv.width;
                match self.pv.gt.get(i * p..(i + 1) * p) {
                    Some(g) => Value::array(call_alleles(g).iter().map(|&a| Value::Num(f64::from(a))).collect()),
                    None => return Ok(None),
                }
            }
            "AB" if self.pv.computed_ab.is_some() => match self.pv.computed_ab.as_ref().and_then(|ab| ab.get(i)) {
                Some(&ab) => Value::Num(f64::from(ab)),
                None => return Ok(None),
            },
            _ => match self.column(name) {
                // One value per sample is a number; more is an array.
                Some(Column::Int { n, data }) if *n > 0 => match data.get(i * n..(i + 1) * n) {
                    Some(v) => nums(v, *n == 1),
                    None => return Ok(None),
                },
                Some(Column::Float { n, data }) if *n > 0 => match data.get(i * n..(i + 1) * n) {
                    Some(v) => nums(v, *n == 1),
                    None => return Ok(None),
                },
                Some(Column::Str(values)) => match values.get(i) {
                    Some(v) => Value::str(v),
                    None => return Ok(None),
                },
                _ => return Ok(None),
            },
        }))
    }

    fn info_attr(&mut self, name: &str) -> JsResult<Option<Value>> {
        if let Some((_, v)) = self.pv.info_overrides.iter().rev().find(|(n, _)| n == name) {
            return Ok(v.clone());
        }
        // Upstream never copies these two from the record; it sets its own.
        if name == "impactful" || name == "genic" {
            return Ok(None);
        }
        let Some(raw) = raw_info_field(self.rec, name) else {
            return Ok(None);
        };
        let tag = name.as_bytes();
        let decode_error = |e: rust_htslib::errors::Error| JsError::new(format!("couldn't get field:{name}: {e}"));
        Ok(Some(if raw.flag {
            Value::Bool(true)
        } else if let Some(text) = raw.text {
            Value::str(&text)
        } else if raw.ty == htslib::BCF_BT_FLOAT {
            match self.rec.info(tag).float().map_err(decode_error)? {
                Some(v) => {
                    let values: &[f32] = &v;
                    nums(values, raw.scalar)
                }
                None => return Ok(None),
            }
        } else if is_int(raw.ty) {
            match self.rec.info(tag).integer().map_err(decode_error)? {
                Some(v) => {
                    let values: &[i32] = &v;
                    nums(values, raw.scalar)
                }
                None => return Ok(None),
            }
        } else {
            Value::Bool(true)
        }))
    }

    fn variant_attr(&mut self, name: &str) -> JsResult<Option<Value>> {
        let rec = self.rec;
        let calc = !self.pv.alts.is_empty();
        let c = self.pv.counts;
        // Alternate alleles over the alleles of the calls of class 0, 1 or 2.
        // With diploid calls only this is upstream's
        // (2 * hom_alt + het) / (2 * called samples).
        let aaf = if self.pv.all_alleles > 0 { self.pv.alt_alleles as f64 / self.pv.all_alleles as f64 } else { 0.0 };
        Ok(Some(match name {
            "FILTER" => Value::str(&filter_names(rec)),
            "CHROM" => {
                let rid = rec.rid().ok_or_else(|| JsError::new("variant without a contig"))?;
                let name = rec.header().rid2name(rid).map_err(|e| JsError::new(e.to_string()))?;
                Value::str(&String::from_utf8_lossy(name))
            }
            "start" => Value::Num(rec.pos() as f64),
            "stop" => Value::Num((rec.pos() + rec.rlen()) as f64),
            "POS" => Value::Num((rec.pos() + 1) as f64),
            // A missing QUAL reaches expressions as NaN in the upstream binary.
            "QUAL" => Value::Num(f64::from(rec.qual())),
            "REF" => Value::str(&String::from_utf8_lossy(rec.alleles()[0])),
            "ALT" => Value::array(rec.alleles()[1..].iter().map(|a| Value::str(&String::from_utf8_lossy(a))).collect()),
            "is_multiallelic" => Value::Bool(rec.allele_count() > 2),
            "ID" => Value::str(&String::from_utf8_lossy(&rec.id())),
            "INFO" => Value::Host(HostObj::Info),
            "aaf" if calc => Value::Num(aaf),
            "hwe_score" if calc => Value::Num(hwe_score(c, aaf)),
            "call_rate" if calc => Value::Num(1.0 - c[3] as f64 / self.pv.alts.len() as f64),
            "num_hom_ref" if calc => Value::Num(c[0] as f64),
            "num_het" if calc => Value::Num(c[1] as f64),
            "num_hom_alt" if calc => Value::Num(c[2] as f64),
            "num_unknown" if calc => Value::Num(c[3] as f64),
            _ => return Ok(None),
        }))
    }

    fn lookup(&mut self, obj: HostObj, name: &str) -> JsResult<Option<Value>> {
        match obj {
            HostObj::Sample(i) => self.sample_attr(i as usize, name),
            HostObj::Info => self.info_attr(name),
            HostObj::Variant => self.variant_attr(name),
            HostObj::ImpactOrder => Ok(self.shared.impact_order.get(name).map(|&v| Value::Num(f64::from(v)))),
            HostObj::Vcf => Ok(self.shared.vcf_columns.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone())),
            HostObj::Math | HostObj::Empty => Ok(None),
        }
    }
}

/// Hardy-Weinberg chi-square deviation, as upstream computes it.
fn hwe_score(counts: [usize; 4], aaf: f64) -> f64 {
    let n_called = (counts[0] + counts[1] + counts[2]) as f64;
    let raf = 1.0 - aaf;
    let expected = [raf * raf * n_called, 2.0 * raf * aaf * n_called, aaf * aaf * n_called];
    (0..3).map(|i| (counts[i] as f64 - expected[i]).powi(2) / expected[i].max(1.0)).sum()
}

impl Host for VariantHost<'_> {
    fn get(&mut self, obj: HostObj, name: &str) -> JsResult<Value> {
        if let Some((_, _, v)) = self.pv.arrays.iter().find(|(o, n, _)| *o == obj && n == name) {
            return Ok(v.clone());
        }
        match self.lookup(obj, name)? {
            Some(v) => {
                if matches!(v, Value::Array(_)) && matches!(obj, HostObj::Sample(_) | HostObj::Info | HostObj::Variant) && name != "kids" {
                    self.pv.arrays.push((obj, name.to_string(), v.clone()));
                }
                Ok(v)
            }
            // VCF, Math and the empty placeholder are plain objects upstream.
            None if matches!(obj, HostObj::Vcf | HostObj::Math | HostObj::Empty) => Ok(Value::Undefined),
            // ImpactOrder stays strict even when attribute checking is off.
            None if !self.shared.strict && obj != HostObj::ImpactOrder => Ok(Value::Undefined),
            None => err(format!("unknown attribute:{name}")),
        }
    }

    fn has(&mut self, obj: HostObj, name: &str) -> bool {
        matches!(self.lookup(obj, name), Ok(Some(_)))
    }

    fn debug(&mut self, message: &str) {
        eprintln!("{message}");
    }
}

/// Per-row view of a group: which engine global each column binds to.
struct BoundGroup {
    slots: Vec<u32>,
    group: Group,
}

pub struct Config {
    pub skip_non_variable: bool,
    pub allow_fmt_strings: bool,
    pub strict: bool,
    pub impact_order: ImpactOrder,
    /// Run JavaScript in QuickJS instead of the native engine.
    pub quickjs: bool,
}

pub struct Evaluator {
    engine: Engine,
    /// Language of the command-line expressions.
    pub lang: crate::engine::Lang,
    /// True when JavaScript runs in QuickJS.
    quickjs: bool,
    shared: Shared,
    pv: PerVariant,
    info_expr: Option<Program>,
    pub trio_exprs: Vec<NamedExpr>,
    /// Group expressions followed by sample expressions, as upstream orders them.
    pub group_exprs: Vec<NamedExpr>,
    pub family_exprs: Vec<NamedExpr>,
    /// (kid, dad, mom)
    trios: Vec<[usize; 3]>,
    families: Vec<Vec<usize>>,
    groups: Vec<BoundGroup>,
    slot_kid: u32,
    slot_dad: u32,
    slot_mom: u32,
    slot_fam: u32,
    skip_non_variable: bool,
    info_warnings: usize,
    warned_female_haploid: bool,
    /// Annotation archives applied to every record before evaluation.
    pub gnotaters: Vec<Gnotater>,
}

/// Find the CSQ-style fields upstream would use. For each of ANN, CSQ, BCSQ
/// it takes that field's description, or falls back to the first of CSQ,
/// BCSQ, ANN that has one. That fallback is why `VCF.CSQ` exists for a VCF
/// annotated only with BCSQ.
pub fn detect_gene_fields(descriptions: &dyn Fn(&str) -> Option<String>) -> Result<Vec<GeneFields>> {
    detect_gene_fields_among(&["ANN", "CSQ", "BCSQ"], descriptions)
}

/// As `detect_gene_fields`, for a caller-chosen list of field names.
pub fn detect_gene_fields_among(fields: &[&str], descriptions: &dyn Fn(&str) -> Option<String>) -> Result<Vec<GeneFields>> {
    let mut out = Vec::new();
    for &field in fields {
        let description = [field, "CSQ", "BCSQ", "ANN"].iter().find_map(|f| descriptions(f));
        let Some(description) = description else { continue };
        match impact::gene_fields(field, &description) {
            Ok(Some(gf)) => out.push(gf),
            Ok(None) => {}
            Err(msg) => bail!(msg),
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
impl Evaluator {
    pub fn new(
        samples: Vec<Sample>,
        groups: Vec<Group>,
        gene_fields: Vec<GeneFields>,
        config: Config,
    ) -> Result<Self> {
        let mut engine = if config.quickjs { Engine::with_quickjs().map_err(anyhow::Error::msg)? } else { Engine::new() };
        engine.set_global_by_name("INFO", Value::Host(HostObj::Info));
        engine.set_global_by_name("variant", Value::Host(HostObj::Variant));
        engine.set_global_by_name("VCF", Value::Host(HostObj::Vcf));
        engine.set_global_by_name("ImpactOrder", Value::Host(HostObj::ImpactOrder));
        engine.set_global_by_name("empty", Value::Host(HostObj::Empty));

        let prelude = engine.compile_js_file(include_str!("engine/prelude.js")).map_err(anyhow::Error::msg)?;
        let mut no_host = NoHost;
        engine.run(&prelude, &mut no_host).map_err(|e| anyhow::anyhow!("error loading prelude: {e}"))?;

        let relatives = samples
            .iter()
            .map(|s| {
                let mut rel = Relatives { dad: None, mom: None, kids: None };
                if s.dad_declared() {
                    match s.dad {
                        Some(d) => rel.dad = Some(d),
                        None => return rel,
                    }
                }
                if s.mom_declared() {
                    match s.mom {
                        Some(m) => rel.mom = Some(m),
                        None => return rel,
                    }
                }
                rel.kids = Some(Value::array(s.kids.iter().map(|&k| Value::Host(HostObj::Sample(k as u32))).collect()));
                rel
            })
            .collect();

        let mut families: Vec<(String, Vec<usize>)> = Vec::new();
        for (i, s) in samples.iter().enumerate() {
            match families.iter_mut().find(|(f, _)| *f == s.family_id) {
                Some((_, members)) => members.push(i),
                None => families.push((s.family_id.clone(), vec![i])),
            }
        }

        let trios = ped::trio_kids(&samples)
            .into_iter()
            .map(|k| [k, samples[k].dad.expect("trio"), samples[k].mom.expect("trio")])
            .collect();

        let bound_groups = groups
            .into_iter()
            .map(|g| BoundGroup { slots: g.header.iter().map(|h| engine.global_slot(h)).collect(), group: g })
            .collect();

        let vcf_columns = gene_fields
            .iter()
            .map(|g| (g.csq_field.clone(), Value::array(g.columns.iter().map(|c| Value::str(c)).collect())))
            .collect();

        Ok(Evaluator {
            slot_kid: engine.global_slot("kid"),
            slot_dad: engine.global_slot("dad"),
            slot_mom: engine.global_slot("mom"),
            slot_fam: engine.global_slot("fam"),
            engine,
            shared: Shared {
                samples,
                relatives,
                gene_fields,
                vcf_columns,
                impact_order: config.impact_order,
                allow_fmt_strings: config.allow_fmt_strings,
                strict: config.strict,
            },
            pv: PerVariant::default(),
            lang: crate::engine::Lang::Js,
            quickjs: config.quickjs,
            info_expr: None,
            trio_exprs: Vec::new(),
            group_exprs: Vec::new(),
            family_exprs: Vec::new(),
            trios,
            families: {
                // Upstream keeps families in a hash table and visits them in
                // its iteration order, which shows in the order of sample ids
                // inside a --family-expr INFO value.
                let ids: Vec<&str> = families.iter().map(|(id, _)| id.as_str()).collect();
                crate::nimtable::iteration_order(&ids).into_iter().map(|i| families[i].1.clone()).collect()
            },
            groups: bound_groups,
            skip_non_variable: config.skip_non_variable,
            info_warnings: 0,
            warned_female_haploid: false,
            gnotaters: Vec::new(),
        })
    }

    pub fn samples(&self) -> &[Sample] {
        &self.shared.samples
    }

    pub fn n_trios(&self) -> usize {
        self.trios.len()
    }

    pub fn trio_kid_ids(&self) -> Vec<String> {
        self.trios.iter().map(|t| self.shared.samples[t[0]].id.clone()).collect()
    }

    pub fn compile(&mut self, source: &str) -> Result<Program> {
        match self.lang {
            crate::engine::Lang::Js => self.engine.compile_js(source),
            crate::engine::Lang::Py => self.engine.compile_py(source),
        }
        .map_err(anyhow::Error::msg)
    }

    pub fn set_info_expr(&mut self, source: &str) -> Result<()> {
        self.info_expr = Some(self.compile(source)?);
        Ok(())
    }

    pub fn has_info_expr(&self) -> bool {
        self.info_expr.is_some()
    }

    pub fn has_sample_expressions(&self) -> bool {
        !(self.trio_exprs.is_empty() && self.group_exprs.is_empty() && self.family_exprs.is_empty())
    }

    /// Add the single-column `sample` group used by `--sample-expr`.
    pub fn add_sample_group(&mut self) {
        let n = self.shared.samples.len();
        let group = Group { header: vec!["sample".into()], plural: vec![false], rows: (0..n).map(|i| vec![vec![i]]).collect() };
        let slots = vec![self.engine.global_slot("sample")];
        self.groups.push(BoundGroup { slots, group });
    }

    /// Run a functions file (`--js` or `--py`) so its functions and variables become globals.
    pub fn load_functions(&mut self, source: &str, lang: crate::engine::Lang) -> Result<()> {
        let program = match lang {
            crate::engine::Lang::Js => self.engine.compile_js_file(source),
            crate::engine::Lang::Py => self.engine.compile_py_file(source),
        }
        .map_err(|e| anyhow::anyhow!("error evaluating code: {e}"))?;
        let mut no_host = NoHost;
        self.engine.run(&program, &mut no_host).map_err(|e| anyhow::anyhow!("error evaluating code: {e}"))?;
        Ok(())
    }

    /// Decode genotypes and the FORMAT layout, and compute impact fields.
    fn prepare(&mut self, rec: &mut Record) -> Result<()> {
        let n_samples = rec.sample_count() as usize;
        let pv = &mut self.pv;
        pv.columns.clear();
        pv.info_overrides.clear();
        pv.arrays.clear();
        pv.computed_ab = None;
        pv.gt.clear();
        pv.alts.clear();
        pv.ploidy.clear();
        pv.width = 0;
        pv.counts = [0; 4];
        pv.alt_alleles = 0;
        pv.all_alleles = 0;
        pv.fmt = raw_fmt_fields(rec);

        if n_samples > 0 && pv.fmt.iter().any(|f| f.name == "GT") {
            if let Some(raw) = pv.buffer.integers(rec, "GT") {
                pv.width = raw.len() / n_samples;
                pv.gt = raw.iter().map(|&a| allele_value(a)).collect();
                if pv.width > 0 {
                    for g in pv.gt.chunks(pv.width).map(sample_gt) {
                        pv.alts.push(g.alts);
                        pv.ploidy.push(g.ploidy);
                        // `alts` above 2 (a `1/2` call) counts as unknown, as upstream does.
                        let bucket = if g.unknown() { 3 } else { g.alts as usize };
                        pv.counts[bucket] += 1;
                        if bucket != 3 {
                            pv.alt_alleles += g.alt_alleles();
                            pv.all_alleles += usize::from(g.ploidy);
                        }
                    }
                }
            }
        }

        if rec.allele_count() > 2 {
            let chrom = rec.rid().and_then(|r| rec.header().rid2name(r).ok()).map(|c| String::from_utf8_lossy(c).into_owned()).unwrap_or_default();
            eprintln!(
                "[slivar] warning! found multiallelic site at {chrom}:{}. slivar will do sane things with this, but it's better to decompose",
                rec.pos() + 1
            );
        }

        // A female with a haploid call on X: the pedigree sex or the caller's
        // sex is wrong (45,X aside). Reported once; Y and MT are haploid for everyone.
        if !self.warned_female_haploid {
            let female = (0..pv.ploidy.len()).find(|&i| pv.ploidy[i] == 1 && pv.alts[i] >= 0 && self.shared.samples.get(i).is_some_and(|s| s.sex == crate::ped::Sex::Female));
            if let Some(i) = female {
                let chrom = rec.rid().and_then(|r| rec.header().rid2name(r).ok()).map(|c| String::from_utf8_lossy(c).into_owned()).unwrap_or_default();
                if chrom == "chrX" || chrom == "X" {
                    self.warned_female_haploid = true;
                    eprintln!(
                        "[slivar] warning: {} is female in the pedigree but has a haploid call at {chrom}:{}; check the pedigree sex or the caller's. Reported once.",
                        self.shared.samples[i].id,
                        rec.pos() + 1
                    );
                }
            }
        }

        if !self.shared.gene_fields.is_empty() {
            let mut impactful = false;
            let mut genic = false;
            let mut highest = impact::NO_IMPACT_ORDER;
            for gf in &self.shared.gene_fields {
                if let Some(RawInfo { text: Some(text), .. }) = raw_info_field(rec, &gf.csq_field) {
                    let warnings = &mut self.info_warnings;
                    let h = impact::highest_impact(&text, gf, &self.shared.impact_order, |m| {
                        *warnings += 1;
                        eprintln!("{m}");
                    });
                    highest = highest.min(h.order);
                    impactful |= h.impactful;
                    genic |= h.genic;
                }
            }
            for (tag, on) in [(&b"impactful"[..], impactful), (&b"genic"[..], genic)] {
                if on { rec.push_info_flag(tag)? } else { rec.clear_info_flag(tag)? }
            }
            rec.push_info_integer(b"highest_impact_order", &[highest])?;
            pv.info_overrides.push(("impactful".into(), Some(Value::Bool(impactful))));
            pv.info_overrides.push(("highest_impact_order".into(), Some(Value::Num(f64::from(highest)))));
            pv.info_overrides.push(("genic".into(), Some(Value::Bool(genic))));
        }
        Ok(())
    }

    /// Work upstream does only once sample expressions are about to run:
    /// derive AB from AD and report a mis-sized AD field.
    fn prepare_allele_balance(pv: &mut PerVariant, rec: &Record) {
        let n_samples = rec.sample_count() as usize;
        let alt_len = (rec.allele_count() as usize).saturating_sub(1);
        // AB: computed from AD unless an AB field precedes AD in the record.
        let ad = pv.fmt.iter().position(|f| f.name == "AD");
        let ab = pv.fmt.iter().position(|f| f.name == "AB");
        if let Some(ad_pos) = ad {
            if ab.is_none_or(|ab_pos| ad_pos < ab_pos) && is_int(pv.fmt[ad_pos].ty) {
                let flat = pv.buffer.integers(rec, "AD").unwrap_or_default();
                // Upstream checks that AD holds (1 + max(1, ALT count)) values
                // per sample, then reads it with a stride of (ALT count + 1).
                // The two differ for records without an ALT allele; the
                // indexing below reproduces upstream there too.
                let stride = alt_len + 1;
                if n_samples > 0 && flat.len() == n_samples * (1 + alt_len.max(1)) {
                    let at = |k: usize| flat.get(k).copied().unwrap_or(0) as f32;
                    let computed = (0..n_samples)
                        .map(|i| {
                            let r = at(stride * i);
                            let mut a = at(stride * i + 1);
                            for j in 2..stride {
                                a += at(stride * i + j);
                            }
                            if r < 0.0 || a < 0.0 { -1.0 } else { a / (a + r).max(1.0) }
                        })
                        .collect();
                    pv.computed_ab = Some(computed);
                } else {
                    eprintln!("[slivar] error !!! please decompose and normalize after setting Number=A for the AD field in your VCF header");
                    eprintln!("         see: https://github.com/brentp/slivar/wiki/decomposing-and-subsetting-vcfs");
                }
            }
        }
        if pv.computed_ab.is_some() || ad.zip(ab).is_some_and(|(a, b)| a < b) {
            // The record's own AB is ignored once AD has been seen first.
            pv.fmt.retain(|f| f.name != "AB");
        }

    }

    /// What to try when the native JavaScript engine lacks a feature it only
    /// meets while evaluating.
    fn engine_hint(&self) -> &'static str {
        if self.lang == crate::engine::Lang::Js && !self.quickjs {
            "\n(--js-engine quickjs runs JavaScript the native engine lacks)"
        } else {
            ""
        }
    }

    /// Evaluate every expression on one variant. `nerrors` counts expression
    /// errors, which upstream tolerates up to a fraction of all variants.
    pub fn evaluate(&mut self, rec: &mut Record, nerrors: &mut usize) -> Result<Vec<ExResult>> {
        for g in self.gnotaters.iter_mut() {
            g.annotate(rec)?;
        }
        self.prepare(rec)?;
        self.engine.begin_variant();
        let pass_through = || vec![ExResult { name: String::new(), samples: Vec::new(), family_only: false }];
        if self.info_expr.is_none() && !self.has_sample_expressions() {
            return Ok(pass_through());
        }

        let hint = self.engine_hint();
        let Evaluator { engine, shared, pv, info_expr, trio_exprs, group_exprs, family_exprs, trios, families, groups, .. } = self;
        let mut host = VariantHost { rec, shared, pv };

        if let Some(program) = info_expr {
            match engine.check(program, &mut host) {
                Ok(true) => {}
                Ok(false) => return Ok(Vec::new()),
                Err(e) if e.unsupported => bail!("{e}{}\nin expression: {}", hint, program.source),
                Err(e) => {
                    // Upstream passes the variant when the INFO expression errors.
                    eprintln!("[slivar] error evaluating info expression (this can happen if a field is missing):");
                    eprintln!("error from {}: {e} for expression:{}\n", if self.lang == crate::engine::Lang::Py { "python" } else { "duktape" }, program.source);
                }
            }
        }
        if trio_exprs.is_empty() && group_exprs.is_empty() && family_exprs.is_empty() {
            return Ok(pass_through());
        }
        let mut out = Vec::new();
        if trios.is_empty() && groups.is_empty() && families.is_empty() {
            return Ok(out);
        }
        Self::prepare_allele_balance(host.pv, host.rec);
        let ids = |idx: &[usize]| -> Vec<String> { idx.iter().map(|&i| shared.samples[i].id.clone()).collect() };
        let python = self.lang == crate::engine::Lang::Py;
        let warn = |e: &dyn std::fmt::Display, source: &str, host: &VariantHost, nerrors: &mut usize| {
            *nerrors += 1;
            if *nerrors < 10 {
                eprintln!("[slivar] {} error. this can some times happen when a field is missing.", if python { "python" } else { "javascript" });
                eprintln!("error from {}: {e} for expression:{source}\n", if python { "python" } else { "duktape" });
                eprintln!("[slivar] occured with variant:{}:{}", String::from_utf8_lossy(&host.rec.id()), host.rec.pos() + 1);
                eprintln!("[slivar] continuing execution.");
            }
            if *nerrors == 10 {
                eprintln!("[slivar] not reporting further errors.");
            }
        };
        let finish = |host: &mut VariantHost, out: &mut Vec<ExResult>, name: &str, matching: Vec<String>| {
            if matching.is_empty() {
                host.pv.info_overrides.push((name.to_string(), None));
            } else {
                host.pv.info_overrides.push((name.to_string(), Some(Value::str(&matching.join(",")))));
                out.push(ExResult { name: name.to_string(), samples: matching, family_only: false });
            }
        };

        for expr in trio_exprs.iter() {
            let mut matching = Vec::new();
            for trio in trios.iter() {
                if self.skip_non_variable && trio.iter().all(|&s| host.pv.alts.get(s).copied().unwrap_or(-1) <= 0) {
                    continue;
                }
                engine.set_global(self.slot_kid, Value::Host(HostObj::Sample(trio[0] as u32)));
                engine.set_global(self.slot_dad, Value::Host(HostObj::Sample(trio[1] as u32)));
                engine.set_global(self.slot_mom, Value::Host(HostObj::Sample(trio[2] as u32)));
                match engine.check(&expr.program, &mut host) {
                    Ok(true) => matching.push(trio[0]),
                    Ok(false) => {}
                    Err(e) if e.unsupported => bail!("{e}{}\nin expression: {}", hint, expr.program.source),
                    Err(e) => warn(&e, &expr.program.source, &host, nerrors),
                }
            }
            finish(&mut host, &mut out, &expr.name, ids(&matching));
        }

        for expr in group_exprs.iter() {
            let mut matching = Vec::new();
            for bound in groups.iter() {
                for row in &bound.group.rows {
                    for (k, col) in row.iter().enumerate() {
                        let value = if col.is_empty() {
                            Value::Host(HostObj::Empty)
                        } else if !bound.group.plural[k] {
                            Value::Host(HostObj::Sample(col[0] as u32))
                        } else {
                            Value::array(col.iter().map(|&s| Value::Host(HostObj::Sample(s as u32))).collect())
                        };
                        engine.set_global(bound.slots[k], value);
                    }
                    match engine.check(&expr.program, &mut host) {
                        Ok(true) => match row.first().and_then(|c| c.first()) {
                            Some(&first) => matching.push(first),
                            None => bail!("group rows must have a sample in their first column"),
                        },
                        Ok(false) => {}
                        Err(e) if e.unsupported => bail!("{e}{}\nin expression: {}", hint, expr.program.source),
                    Err(e) => warn(&e, &expr.program.source, &host, nerrors),
                    }
                }
            }
            finish(&mut host, &mut out, &expr.name, ids(&matching));
        }

        for expr in family_exprs.iter() {
            let mut matching = Vec::new();
            for fam in families.iter() {
                engine.set_global(self.slot_fam, Value::array(fam.iter().map(|&s| Value::Host(HostObj::Sample(s as u32))).collect()));
                match engine.check(&expr.program, &mut host) {
                    Ok(true) => {
                        let affected: Vec<usize> = fam.iter().copied().filter(|&s| shared.samples[s].affected).collect();
                        if affected.is_empty() {
                            let family_id = shared.samples[fam[0]].family_id.clone();
                            if *nerrors < 10 {
                                eprintln!(
                                    "[slivar] WARNING !!! using --family-expr without any affected samples. Adding family_id: '{family_id}' to the INFO list for '{}'",
                                    expr.name
                                );
                                *nerrors += 1;
                                if *nerrors == 10 {
                                    eprintln!("[slivar] not reporting futher warnings");
                                }
                            }
                            out.push(ExResult { name: expr.name.clone(), samples: vec![family_id], family_only: true });
                        } else {
                            matching.extend(affected);
                        }
                    }
                    Ok(false) => {}
                    Err(e) if e.unsupported => bail!("{e}{}\nin expression: {}", hint, expr.program.source),
                    Err(e) => warn(&e, &expr.program.source, &host, nerrors),
                }
            }
            finish(&mut host, &mut out, &expr.name, ids(&matching));
        }
        Ok(out)
    }
}

/// Host used while loading function files, before any variant exists.
pub struct NoHost;

impl Host for NoHost {
    fn get(&mut self, _obj: HostObj, name: &str) -> JsResult<Value> {
        err(format!("unknown attribute:{name} (no variant is loaded yet)"))
    }
    fn has(&mut self, _obj: HostObj, _name: &str) -> bool {
        false
    }
    fn debug(&mut self, message: &str) {
        eprintln!("{message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allele_values_decode_like_htslib() {
        assert_eq!(allele_value(0), -1); // missing
        assert_eq!(allele_value(2), 0); // REF, unphased
        assert_eq!(allele_value(5), 1); // first ALT, phased
        assert_eq!(allele_value(i32::MIN + 1), -2147483647); // padding of a haploid call

        assert!(matches!(nums(&[3i32], true), Value::Num(n) if n == 3.0));
        assert!(matches!(nums(&[3i32], false), Value::Array(_)));
    }

    #[test]
    fn alts_follow_upstream_rules() {
        assert_eq!(genotype_alts(&[0, 0]), 0);
        assert_eq!(genotype_alts(&[0, 1]), 1);
        assert_eq!(genotype_alts(&[1, 1]), 2);
        assert_eq!(genotype_alts(&[-1, -1]), -1);
        assert_eq!(genotype_alts(&[-1, 1]), 1); // ./1
        assert_eq!(genotype_alts(&[0, -1]), 0); // 0/.
        assert_eq!(genotype_alts(&[-1]), -1);
        assert_eq!(genotype_alts(&[1]), 1);
        assert_eq!(genotype_alts(&[0, 1, 1]), 2);
    }

    fn ap(g: SampleGt) -> (i8, u8) {
        (g.alts, g.ploidy)
    }

    #[test]
    fn haploid_calls_keep_their_own_ploidy() {
        let hemi_alt = sample_gt(&[1, GT_PAD]); // `1` next to a diploid sample
        assert_eq!(ap(hemi_alt), (2, 1));
        assert!(hemi_alt.hemi() && hemi_alt.hom_alt() && !hemi_alt.het() && !hemi_alt.unknown());
        assert_eq!(hemi_alt.alt_alleles(), 1);
        assert_eq!(ap(sample_gt(&[2])), (2, 1), "haploid call to the second ALT");
        assert_eq!(sample_gt(&[2]).first, 2);
        assert_eq!(hemi_alt.first, 1);
        assert_eq!(sample_gt(&[-1]).first, -1);
        assert_eq!(sample_gt(&[0, 1]).first, 0);

        let hemi_ref = sample_gt(&[0]); // every sample of the record haploid
        assert_eq!(ap(hemi_ref), (0, 1));
        assert!(hemi_ref.hemi() && hemi_ref.hom_ref() && !hemi_ref.hom_alt());

        let missing = sample_gt(&[-1, GT_PAD]); // `.`
        assert_eq!(ap(missing), (-1, 1));
        assert!(missing.unknown() && !missing.hemi());
        assert_eq!(missing.alt_alleles(), 0);

        let het = sample_gt(&[0, 1]);
        assert_eq!(ap(het), (1, 2));
        assert!(het.het() && !het.hemi() && !het.hom_alt());
        assert!(sample_gt(&[1, 1]).hom_alt() && !sample_gt(&[1, 1]).hemi());
        assert_eq!(sample_gt(&[1, 1]).alt_alleles(), 2);
        assert_eq!(sample_gt(&[0, 2]).alt_alleles(), 2, "upstream counts the allele index");
        assert_eq!(ap(sample_gt(&[-1, -1])), (-1, 2));
        assert_eq!(ap(sample_gt(&[0, 1, GT_PAD])), (1, 2)); // diploid in a triploid record
        assert_eq!(ap(sample_gt(&[1, 1, 1])), (3, 3));
        assert!(sample_gt(&[1, 1, 1]).unknown());
        assert!(sample_gt(&[0, 1, 1]).hom_alt(), "as upstream: the sum is 2");
        assert_eq!(ap(sample_gt(&[GT_PAD, GT_PAD])), (-1, 0));
    }

    #[test]
    fn upstream_class_reads_the_padding() {
        // What duo-del and ddc see: hts-nim's `alts` on the padded slice.
        assert_eq!(genotype_alts(&[1, GT_PAD]), -1); // haploid call padded to diploid
        assert_eq!(genotype_alts(&[0, GT_PAD]), -1);
        assert_eq!(genotype_alts(&[1]), 1); // every call of the record haploid: het
        assert_eq!(genotype_alts(&[0, 1, GT_PAD]), 1); // padding in a 3-wide record is skipped
        assert_eq!(genotype_alts(&[0, GT_PAD, GT_PAD]), 0);
        assert_eq!(genotype_alts(&[1, GT_PAD, GT_PAD]), 1);
    }

    #[test]
    fn hwe_is_zero_at_equilibrium() {
        // 25 hom-ref, 50 het, 25 hom-alt at allele frequency 0.5
        assert!(hwe_score([25, 50, 25, 0], 0.5).abs() < 1e-9);
        assert!(hwe_score([50, 0, 50, 0], 0.5) > 6.0);
    }

    #[test]
    fn gene_field_detection_uses_upstream_fallback() {
        let bcsq = "x. Format: '[*]consequence|gene|transcript|biotype'".to_string();
        let found = detect_gene_fields(&|f| (f == "BCSQ").then(|| bcsq.clone())).unwrap();
        let names: Vec<&str> = found.iter().map(|g| g.csq_field.as_str()).collect();
        assert_eq!(names, vec!["ANN", "CSQ", "BCSQ"]);
        assert!(detect_gene_fields(&|_| None).unwrap().is_empty());
    }
}
