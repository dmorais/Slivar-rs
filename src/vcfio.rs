//! VCF/BCF reading and writing through htslib directly.
//!
//! rust-htslib's reader and writer are not used because upstream slivar's
//! behaviour depends on details they hide: restricting the reader to a subset
//! of samples (the indexed reader works on a private copy of the header),
//! region queries exactly as hts-nim issues them, and writing records whose
//! contig was not declared in the header. Everything `unsafe` about file
//! handles lives in this module.

use anyhow::{bail, Context, Result};
use rust_htslib::bcf::header::HeaderView;
use rust_htslib::bcf::Record;
use rust_htslib::htslib;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::{c_int, c_void};
use std::ptr;
use std::sync::Arc;

pub struct VcfReader {
    fp: *mut htslib::htsFile,
    header: Arc<HeaderView>,
    path: String,
    is_vcf: bool,
    tbx: *mut htslib::tbx_t,
    idx: *mut htslib::hts_idx_t,
    itr: *mut htslib::hts_itr_t,
    /// True once `query` has been called: reads then come from the iterator.
    querying: bool,
    line: htslib::kstring_t,
}

impl VcfReader {
    pub fn open(path: &str) -> Result<Self> {
        let c_path = CString::new(path)?;
        // SAFETY: both arguments are valid NUL-terminated strings.
        let fp = unsafe { htslib::hts_open(c_path.as_ptr(), c"r".as_ptr()) };
        if fp.is_null() {
            bail!("couldn't open:{path}");
        }
        // SAFETY: `fp` is a valid open file.
        let hdr = unsafe { htslib::bcf_hdr_read(fp) };
        if hdr.is_null() {
            // SAFETY: `fp` is valid and not used again.
            unsafe { htslib::hts_close(fp) };
            bail!("couldn't read a VCF/BCF header from:{path}");
        }
        // SAFETY: `fp` is valid; a failure to add threads is not fatal.
        unsafe { htslib::hts_set_threads(fp, 2) };
        // SAFETY: `fp` is valid; `format` is plain data.
        let is_vcf = unsafe { (*fp).format.format } == htslib::htsExactFormat_vcf;
        Ok(VcfReader {
            fp,
            // SAFETY: `hdr` is a valid header whose ownership moves to the view,
            // which destroys it when the last reference is dropped.
            header: Arc::new(unsafe { HeaderView::from_ptr(hdr) }),
            path: path.to_string(),
            is_vcf,
            tbx: ptr::null_mut(),
            idx: ptr::null_mut(),
            itr: ptr::null_mut(),
            querying: false,
            line: htslib::kstring_t { l: 0, m: 0, s: ptr::null_mut() },
        })
    }

    pub fn header(&self) -> &HeaderView {
        &self.header
    }

    fn hdr(&self) -> *mut htslib::bcf_hdr_t {
        // SAFETY: the pointer is used only while `self.header` is alive.
        unsafe { self.header.as_ptr() }
    }

    pub fn empty_record(&self) -> Record {
        Record::new(self.header.clone())
    }

    /// Sample names in column order. Safe for sites-only files.
    pub fn samples(&self) -> Vec<String> {
        // SAFETY: `samples` holds `n[BCF_DT_SAMPLE]` valid C strings.
        unsafe {
            let h = &*self.hdr();
            (0..h.n[htslib::BCF_DT_SAMPLE as usize] as usize)
                .map(|i| CStr::from_ptr(*h.samples.add(i)).to_string_lossy().into_owned())
                .collect()
        }
    }

    /// The key/value pairs of every header line of one kind (BCF_HL_INFO,
    /// BCF_HL_FMT). Bytes that are not UTF-8 are replaced, never fatal.
    fn declarations(&self, kind: u32) -> Vec<HashMap<String, String>> {
        let mut out = Vec::new();
        // SAFETY: `hrec` holds `nhrec` valid records, each with `nkeys`
        // key and value C strings (a value may be null).
        unsafe {
            let h = &*self.hdr();
            for i in 0..h.nhrec.max(0) as usize {
                let rec = &**h.hrec.add(i);
                if rec.type_ != kind as c_int {
                    continue;
                }
                let mut pairs = HashMap::new();
                for k in 0..rec.nkeys.max(0) as usize {
                    let (key, val) = (*rec.keys.add(k), *rec.vals.add(k));
                    if key.is_null() || val.is_null() {
                        continue;
                    }
                    pairs.insert(CStr::from_ptr(key).to_string_lossy().into_owned(), CStr::from_ptr(val).to_string_lossy().into_owned());
                }
                out.push(pairs);
            }
        }
        out
    }

    /// INFO fields declared in the header as (id, Type, Description).
    pub fn info_declarations(&self) -> Vec<(String, String, String)> {
        self.declarations(htslib::BCF_HL_INFO)
            .into_iter()
            .filter_map(|v| Some((v.get("ID")?.clone(), v.get("Type").cloned().unwrap_or_default(), v.get("Description").map(|d| d.trim_matches('"').to_string()).unwrap_or_default())))
            .collect()
    }

    /// FORMAT fields declared in the header as (id, Type).
    pub fn format_declarations(&self) -> Vec<(String, String)> {
        self.declarations(htslib::BCF_HL_FMT).into_iter().filter_map(|v| Some((v.get("ID")?.clone(), v.get("Type").cloned().unwrap_or_default()))).collect()
    }

    /// Decode only these samples from now on; an empty list drops them all.
    /// Must be called before the first record is read.
    pub fn set_samples(&mut self, ids: &[&str]) -> Result<()> {
        // Names are passed to htslib in the header's own bytes: a name that
        // is not UTF-8 was shown to the caller with its odd bytes replaced.
        let mut raw: HashMap<String, Vec<u8>> = HashMap::new();
        // SAFETY: `samples` holds `n[BCF_DT_SAMPLE]` valid C strings.
        unsafe {
            let h = &*self.hdr();
            for i in 0..h.n[htslib::BCF_DT_SAMPLE as usize] as usize {
                let name = CStr::from_ptr(*h.samples.add(i));
                raw.insert(name.to_string_lossy().into_owned(), name.to_bytes().to_vec());
            }
        }
        let mut joined: Vec<u8> = Vec::new();
        for (i, id) in ids.iter().enumerate() {
            if i > 0 {
                joined.push(b',');
            }
            joined.extend_from_slice(raw.get(*id).map_or(id.as_bytes(), Vec::as_slice));
        }
        let list = CString::new(joined)?;
        let arg = if ids.is_empty() { ptr::null() } else { list.as_ptr() };
        // SAFETY: the header is valid and no record has been read yet.
        let ret = unsafe { htslib::bcf_hdr_set_samples(self.hdr(), arg, 0) };
        if ret < 0 {
            bail!("error setting samples in {}", self.path);
        }
        self.sync()
    }

    pub fn append_header_line(&mut self, line: &str) -> Result<()> {
        let c_line = CString::new(line)?;
        // SAFETY: the header and the line are valid.
        if unsafe { htslib::bcf_hdr_append(self.hdr(), c_line.as_ptr()) } != 0 {
            bail!("error adding field to header: {line}");
        }
        Ok(())
    }

    pub fn sync(&mut self) -> Result<()> {
        // SAFETY: the header is valid.
        if unsafe { htslib::bcf_hdr_sync(self.hdr()) } != 0 {
            bail!("error updating the header of {}", self.path);
        }
        Ok(())
    }

    /// Start iterating over a region, parsed the way hts-nim does: the contig
    /// is the text before the first ':', coordinates come from htslib.
    pub fn query(&mut self, region: &str) -> Result<()> {
        let c_region = CString::new(region)?;
        let contig = CString::new(region.split(':').next().unwrap_or(region))?;
        let (mut beg, mut end): (c_int, c_int) = (0, 0);
        // SAFETY: all pointers are valid for the duration of each call; index
        // and iterator pointers are checked before use.
        unsafe {
            htslib::hts_parse_reg(c_region.as_ptr(), &mut beg, &mut end);
            if !self.itr.is_null() {
                htslib::hts_itr_destroy(self.itr);
                self.itr = ptr::null_mut();
            }
            let c_path = CString::new(self.path.as_str())?;
            if self.is_vcf {
                if self.tbx.is_null() {
                    self.tbx = htslib::tbx_index_load(c_path.as_ptr());
                }
                if self.tbx.is_null() {
                    bail!("No Index found for {}", self.path);
                }
                let tid = htslib::tbx_name2id(self.tbx, contig.as_ptr());
                if tid >= 0 {
                    self.itr = htslib::hts_itr_query((*self.tbx).idx, tid, i64::from(beg), i64::from(end), Some(htslib::tbx_readrec));
                }
            } else {
                if self.idx.is_null() {
                    self.idx = htslib::hts_idx_load(c_path.as_ptr(), htslib::HTS_FMT_CSI as c_int);
                }
                if self.idx.is_null() {
                    bail!("No Index found for {}", self.path);
                }
                let tid = htslib::bcf_hdr_id2int(self.hdr(), htslib::BCF_DT_CTG as c_int, contig.as_ptr());
                if tid >= 0 {
                    self.itr = htslib::hts_itr_query(self.idx, tid, i64::from(beg), i64::from(end), Some(htslib::bcf_readrec));
                }
            }
        }
        // A contig absent from the file leaves no iterator: zero records.
        self.querying = true;
        Ok(())
    }

    /// Read the next record. Ok(false) at the end of the file or region.
    pub fn read(&mut self, rec: &mut Record) -> Result<bool> {
        if !self.read_raw(rec)? {
            return Ok(false);
        }
        update_rlen(rec);
        Ok(true)
    }

    fn read_raw(&mut self, rec: &mut Record) -> Result<bool> {
        // SAFETY: `fp`, the header and `rec.inner` are valid; the iterator and
        // index pointers are non-null whenever they are dereferenced.
        unsafe {
            if !self.querying {
                return match htslib::bcf_read(self.fp, self.hdr(), rec.inner) {
                    0 => Ok(true),
                    -1 => Ok(false),
                    _ => bail!("error reading a variant from {}", self.path),
                };
            }
            if self.itr.is_null() {
                return Ok(false);
            }
            // htslib returns -1 at the end of the region and a smaller value
            // on a read error. Upstream treats both as the end, which turns a
            // truncated or corrupt file into a short result; here it is an error.
            if self.is_vcf {
                let bgzf = htslib::hts_get_bgzfp(self.fp);
                let n = htslib::hts_itr_next(bgzf, self.itr, &mut self.line as *mut _ as *mut c_void, self.tbx as *mut c_void);
                if n < -1 {
                    bail!("error reading {} (truncated or corrupt file?)", self.path);
                }
                if n < 0 {
                    return Ok(false);
                }
                if htslib::vcf_parse(&mut self.line, self.hdr(), rec.inner) != 0 {
                    bail!("error parsing a variant from {}", self.path);
                }
            } else {
                let bgzf = (*self.fp).fp.bgzf;
                let n = htslib::hts_itr_next(bgzf, self.itr, rec.inner as *mut c_void, ptr::null_mut());
                if n < -1 {
                    bail!("error reading {} (truncated or corrupt file?)", self.path);
                }
                if n < 0 {
                    return Ok(false);
                }
                htslib::bcf_unpack(rec.inner, 3);
                if htslib::bcf_subset_format(self.hdr(), rec.inner) != 0 {
                    bail!("error restricting samples in a variant from {}", self.path);
                }
            }
            Ok(true)
        }
    }
}

/// Reference length of a record as htslib 1.22 computes it. The bundled
/// htslib (1.19) uses only REF and INFO/END; the upstream slivar binary is
/// built with 1.22, which also takes the largest |SVLEN| of the non-insertion
/// alleles and, for gVCF records, FORMAT/LEN. `variant.stop` and `--exclude`
/// depend on this length.
fn reference_length(pos: i64, alleles: &[&[u8]], end: Option<i64>, svlen: Option<&[i32]>, gvcf_len: Option<i64>) -> i64 {
    let len_ref = alleles.first().map(|a| a.len() as i64).unwrap_or(0);
    let end = end.unwrap_or(0);
    let mut len = 0i64;
    if let Some(values) = svlen {
        for (i, &v) in values.iter().enumerate().take(alleles.len().saturating_sub(1)) {
            if alleles[i + 1] == b"<INS>" {
                continue;
            }
            // A missing value counts as zero.
            let v = if v == i32::MIN { 0 } else { i64::from(v).abs() };
            len = len.max(v);
        }
    }
    if len == 0 && end != 0 {
        len = if end > pos { end - pos - 1 } else { 0 };
    }
    let end_svlen = pos + len + 1;
    let mut fmt_len = gvcf_len.unwrap_or(0);
    if fmt_len == 0 && end != 0 {
        fmt_len = if end > pos { end - pos } else { 0 };
    }
    let end_fmtlen = pos + fmt_len;
    (end.max(end_svlen).max(end_fmtlen) - pos).max(len_ref)
}

fn update_rlen(rec: &mut Record) {
    let defined = |tag: &CStr| -> bool {
        // SAFETY: the record's header is valid for the duration of the call.
        unsafe { htslib::bcf_hdr_id2int(rec.header().as_ptr(), htslib::BCF_DT_ID as c_int, tag.as_ptr()) >= 0 }
    };
    let has_svlen = defined(c"SVLEN");
    let has_len = defined(c"LEN");
    if !has_svlen && !has_len {
        return; // htslib 1.19 already agrees with 1.22 for such files
    }
    let rlen = {
        let alleles = rec.alleles();
        let end = rec.info(b"END").integer().ok().flatten().and_then(|v| v.first().copied()).filter(|&e| e != i32::MIN).map(i64::from);
        let svlen: Option<Vec<i32>> = if has_svlen { rec.info(b"SVLEN").integer().ok().flatten().map(|v| v.to_vec()) } else { None };
        let gvcf = alleles.iter().skip(1).any(|a| *a == b"<*>" || *a == b"<NON_REF>");
        let gvcf_len = if has_len && gvcf {
            rec.format(b"LEN").integer().ok().map(|per_sample| {
                per_sample.iter().flat_map(|s| s.iter()).filter(|&&v| v != i32::MIN && v != i32::MIN + 1).map(|&v| i64::from(v)).max().unwrap_or(0).max(0)
            })
        } else {
            None
        };
        reference_length(rec.pos(), &alleles, end, svlen.as_deref(), gvcf_len)
    };
    // SAFETY: `rec.inner` is a valid record owned by `rec`.
    unsafe {
        (*rec.inner).rlen = rlen;
    }
}

impl Drop for VcfReader {
    fn drop(&mut self) {
        // SAFETY: each pointer is either null or owned by this reader.
        unsafe {
            if !self.itr.is_null() {
                htslib::hts_itr_destroy(self.itr);
            }
            if !self.tbx.is_null() {
                htslib::tbx_destroy(self.tbx);
            }
            if !self.idx.is_null() {
                htslib::hts_idx_destroy(self.idx);
            }
            if !self.line.s.is_null() {
                libc::free(self.line.s as *mut c_void);
            }
            htslib::hts_close(self.fp);
        }
    }
}

pub struct VcfWriter {
    fp: *mut htslib::htsFile,
    hdr: *mut htslib::bcf_hdr_t,
    path: String,
}

impl VcfWriter {
    /// Open `path` and write a copy of the reader's header. The format follows
    /// the file name as in hts-nim: `.gz` is bgzipped VCF, `.bcf` is BCF,
    /// anything else is plain VCF.
    pub fn create(path: &str, reader: &VcfReader) -> Result<Self> {
        let mode = if path.ends_with(".gz") {
            c"wz"
        } else if path.ends_with(".bcf") {
            c"wb"
        } else {
            c"w"
        };
        let c_path = CString::new(path)?;
        // SAFETY: arguments are valid C strings; results are checked.
        unsafe {
            let fp = htslib::hts_open(c_path.as_ptr(), mode.as_ptr());
            if fp.is_null() {
                bail!("couldn't open:{path}");
            }
            htslib::hts_set_threads(fp, 2);
            let hdr = htslib::bcf_hdr_dup(reader.hdr());
            if hdr.is_null() || htslib::bcf_hdr_write(fp, hdr) != 0 {
                htslib::hts_close(fp);
                bail!("couldn't write the header to:{path}");
            }
            Ok(VcfWriter { fp, hdr, path: path.to_string() })
        }
    }

    pub fn write(&mut self, reader: &mut VcfReader, rec: &mut Record) -> Result<()> {
        // SAFETY: `rec.inner`, both headers and `fp` are valid.
        unsafe {
            let b = &mut *rec.inner;
            if b.errcode & htslib::BCF_ERR_CTG_UNDEF as c_int != 0 {
                // The input did not declare this contig. htslib added it to
                // the reader's header while parsing; add it to ours too so the
                // record's contig id resolves, as hts-nim does.
                let name = rec.rid().and_then(|rid| reader.header().rid2name(rid).ok()).context("variant on an unknown contig")?;
                let line = CString::new(format!("##contig=<ID={}>", String::from_utf8_lossy(name)))?;
                if htslib::bcf_hdr_append(self.hdr, line.as_ptr()) != 0 || htslib::bcf_hdr_sync(self.hdr) != 0 {
                    bail!("couldn't add a contig to the output header");
                }
                reader.sync()?;
                b.errcode &= !(htslib::BCF_ERR_CTG_UNDEF as c_int);
            }
            if htslib::bcf_write(self.fp, self.hdr, rec.inner) != 0 {
                bail!("error writing variant to {}", self.path);
            }
        }
        Ok(())
    }

    /// Flush and close, reporting a failed close (for example a full disk).
    pub fn finish(mut self) -> Result<()> {
        let fp = std::mem::replace(&mut self.fp, ptr::null_mut());
        // SAFETY: `fp` is valid and is not used again.
        if unsafe { htslib::hts_close(fp) } != 0 {
            bail!("error closing {}", self.path);
        }
        Ok(())
    }
}

impl Drop for VcfWriter {
    fn drop(&mut self) {
        // SAFETY: each pointer is either null or owned by this writer.
        unsafe {
            if !self.fp.is_null() {
                htslib::hts_close(self.fp);
            }
            htslib::bcf_hdr_destroy(self.hdr);
        }
    }
}

/// One htslib-allocated buffer. htslib grows it with realloc and tracks its
/// capacity in elements of the requested type, so a buffer must only ever be
/// used with one type.
struct RawBuffer {
    ptr: *mut c_void,
    capacity: c_int,
}

impl Default for RawBuffer {
    fn default() -> Self {
        RawBuffer { ptr: ptr::null_mut(), capacity: 0 }
    }
}

impl Drop for RawBuffer {
    fn drop(&mut self) {
        // SAFETY: the buffer was allocated by htslib with malloc/realloc, or is null.
        unsafe { libc::free(self.ptr) }
    }
}

impl RawBuffer {
    /// Number of values htslib wrote, or None when the tag is absent or has
    /// another type.
    fn fill(&mut self, rec: &Record, tag: &str, ty: u32) -> Option<usize> {
        let c_tag = CString::new(tag).ok()?;
        // SAFETY: the record and its header are valid; htslib grows the buffer
        // itself and keeps `capacity` in step.
        let n = unsafe { htslib::bcf_get_format_values(rec.header().as_ptr(), rec.inner, c_tag.as_ptr(), &mut self.ptr, &mut self.capacity, ty as c_int) };
        (n >= 0).then_some(n as usize)
    }

    /// The first `n` values as a slice of `T`; empty when there is nothing.
    ///
    /// SAFETY: the caller guarantees htslib wrote `n` values of type `T`.
    unsafe fn values<T>(&self, n: usize) -> &[T] {
        if n == 0 || self.ptr.is_null() {
            return &[];
        }
        std::slice::from_raw_parts(self.ptr as *const T, n)
    }
}

/// Reusable buffers for FORMAT values, one per value type.
#[derive(Default)]
pub struct FormatBuffer {
    ints: RawBuffer,
    floats: RawBuffer,
    chars: RawBuffer,
}

impl FormatBuffer {
    /// All samples' integer values, padded to a fixed count per sample.
    /// Missing values and padding keep htslib's sentinel values.
    pub fn integers(&mut self, rec: &Record, tag: &str) -> Option<Vec<i32>> {
        let n = self.ints.fill(rec, tag, htslib::BCF_HT_INT)?;
        // SAFETY: htslib wrote `n` i32 values into this integer-only buffer.
        Some(unsafe { self.ints.values::<i32>(n) }.to_vec())
    }

    pub fn floats(&mut self, rec: &Record, tag: &str) -> Option<Vec<f32>> {
        let n = self.floats.fill(rec, tag, htslib::BCF_HT_REAL)?;
        // SAFETY: htslib wrote `n` f32 values into this float-only buffer.
        Some(unsafe { self.floats.values::<f32>(n) }.to_vec())
    }

    /// One string per sample.
    pub fn strings(&mut self, rec: &Record, tag: &str, n_samples: usize) -> Option<Vec<String>> {
        let n = self.chars.fill(rec, tag, htslib::BCF_HT_STR)?;
        if n_samples == 0 {
            return Some(Vec::new());
        }
        let width = (n / n_samples).max(1);
        // SAFETY: htslib wrote `n` bytes into this byte-only buffer.
        let bytes = unsafe { self.chars.values::<u8>(n) };
        let mut out: Vec<String> = bytes
            .chunks(width)
            .take(n_samples)
            .map(|chunk| {
                let end = chunk.iter().position(|&c| c == 0).unwrap_or(chunk.len());
                String::from_utf8_lossy(&chunk[..end]).into_owned()
            })
            .collect();
        out.resize(n_samples, String::new());
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::reference_length;

    #[test]
    fn reference_length_follows_htslib_1_22() {
        let snv: [&[u8]; 2] = [b"A", b"G"];
        let del: [&[u8]; 2] = [b"A", b"<DEL>"];
        let ins: [&[u8]; 2] = [b"A", b"<INS>"];
        let gvcf: [&[u8]; 2] = [b"A", b"<*>"];
        assert_eq!(reference_length(99, &snv, None, None, None), 1);
        assert_eq!(reference_length(99, &[b"ACGT", b"A"], None, None, None), 4);
        // END alone: 1-based inclusive end 150 from 0-based start 99.
        assert_eq!(reference_length(99, &del, Some(150), None, None), 51);
        // SVLEN alone, either sign: the deleted bases follow the anchor base.
        assert_eq!(reference_length(124, &del, None, Some(&[50]), None), 51);
        assert_eq!(reference_length(124, &del, None, Some(&[-50]), None), 51);
        // The larger of END and SVLEN wins.
        assert_eq!(reference_length(424, &del, Some(430), Some(&[50]), None), 51);
        assert_eq!(reference_length(424, &del, Some(600), Some(&[50]), None), 176);
        // An insertion has no length on the reference; a missing SVLEN is zero.
        assert_eq!(reference_length(99, &ins, None, Some(&[300]), None), 1);
        assert_eq!(reference_length(99, &del, None, Some(&[i32::MIN]), None), 1);
        // gVCF block length from FORMAT/LEN.
        assert_eq!(reference_length(99, &gvcf, None, None, Some(1000)), 1000);
    }
}
