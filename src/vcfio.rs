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

    /// Decode only these samples from now on; an empty list drops them all.
    /// Must be called before the first record is read.
    pub fn set_samples(&mut self, ids: &[&str]) -> Result<()> {
        let list = CString::new(ids.join(","))?;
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
            if self.is_vcf {
                let bgzf = htslib::hts_get_bgzfp(self.fp);
                let n = htslib::hts_itr_next(bgzf, self.itr, &mut self.line as *mut _ as *mut c_void, self.tbx as *mut c_void);
                if n <= 0 {
                    return Ok(false);
                }
                if htslib::vcf_parse(&mut self.line, self.hdr(), rec.inner) > 0 {
                    bail!("error parsing a variant from {}", self.path);
                }
            } else {
                let bgzf = (*self.fp).fp.bgzf;
                if htslib::hts_itr_next(bgzf, self.itr, rec.inner as *mut c_void, ptr::null_mut()) < 0 {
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

/// A reusable htslib-allocated buffer for FORMAT values.
pub struct FormatBuffer {
    ptr: *mut c_void,
    capacity: c_int,
}

impl Default for FormatBuffer {
    fn default() -> Self {
        FormatBuffer { ptr: ptr::null_mut(), capacity: 0 }
    }
}

impl Drop for FormatBuffer {
    fn drop(&mut self) {
        // SAFETY: the buffer was allocated by htslib with malloc/realloc.
        unsafe { libc::free(self.ptr) }
    }
}

impl FormatBuffer {
    /// Number of values htslib wrote, or None when the tag is absent or has
    /// another type. The buffer then holds that many values of `ty`.
    fn fill(&mut self, rec: &Record, tag: &str, ty: u32) -> Option<usize> {
        let c_tag = CString::new(tag).ok()?;
        // SAFETY: the record and its header are valid; htslib grows the buffer
        // itself and keeps `capacity` in step.
        let n = unsafe { htslib::bcf_get_format_values(rec.header().as_ptr(), rec.inner, c_tag.as_ptr(), &mut self.ptr, &mut self.capacity, ty as c_int) };
        (n >= 0).then_some(n as usize)
    }

    /// All samples' integer values, padded to a fixed count per sample.
    /// Missing values and padding keep htslib's sentinel values.
    pub fn integers(&mut self, rec: &Record, tag: &str) -> Option<Vec<i32>> {
        let n = self.fill(rec, tag, htslib::BCF_HT_INT)?;
        // SAFETY: htslib wrote `n` i32 values at `ptr`.
        Some(unsafe { std::slice::from_raw_parts(self.ptr as *const i32, n) }.to_vec())
    }

    pub fn floats(&mut self, rec: &Record, tag: &str) -> Option<Vec<f32>> {
        let n = self.fill(rec, tag, htslib::BCF_HT_REAL)?;
        // SAFETY: htslib wrote `n` f32 values at `ptr`.
        Some(unsafe { std::slice::from_raw_parts(self.ptr as *const f32, n) }.to_vec())
    }

    /// One string per sample.
    pub fn strings(&mut self, rec: &Record, tag: &str, n_samples: usize) -> Option<Vec<String>> {
        let n = self.fill(rec, tag, htslib::BCF_HT_STR)?;
        if n_samples == 0 {
            return Some(Vec::new());
        }
        let width = n / n_samples;
        // SAFETY: htslib wrote `n` bytes: `width` per sample, NUL padded.
        let bytes = unsafe { std::slice::from_raw_parts(self.ptr as *const u8, n) };
        Some(
            bytes
                .chunks(width.max(1))
                .take(n_samples)
                .map(|chunk| {
                    let end = chunk.iter().position(|&c| c == 0).unwrap_or(chunk.len());
                    String::from_utf8_lossy(&chunk[..end]).into_owned()
                })
                .collect(),
        )
    }
}
