//! `make-gnotate` is checked against archives built by upstream slivar 0.3.4
//! (tests/data/gnotate/upstream-*.zip): every data entry must be identical,
//! byte for byte. `args.txt` and `message.txt` hold a version, the command
//! line and a date, so they are checked for shape only.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn entries(path: &Path) -> (Vec<String>, BTreeMap<String, Vec<u8>>) {
    let mut zip = zip::ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
    let mut order = Vec::new();
    let mut map = BTreeMap::new();
    for i in 0..zip.len() {
        let mut e = zip.by_index(i).unwrap();
        let mut bytes = Vec::new();
        e.read_to_end(&mut bytes).unwrap();
        let name = e.name().unwrap().to_string();
        order.push(name.clone());
        map.insert(name, bytes);
    }
    (order, map)
}

struct Built {
    dir: PathBuf,
    exit: i32,
    stderr: String,
}

impl Built {
    fn zip(&self) -> PathBuf {
        self.dir.join("out.zip")
    }
}

impl Drop for Built {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn make(name: &str, args: &[&str]) -> Built {
    let dir = std::env::temp_dir().join(format!("slivar-rs-gnotate-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_slivar-rs"))
        .current_dir(repo())
        .arg("make-gnotate")
        .args(args)
        .arg("--prefix")
        .arg(dir.join("out"))
        .output()
        .unwrap();
    Built { dir, exit: output.status.code().unwrap_or(-1), stderr: String::from_utf8_lossy(&output.stderr).into_owned() }
}

const VOLATILE: [&str; 2] = ["sli.var/args.txt", "sli.var/message.txt"];

fn assert_matches_upstream(name: &str, args: &[&str], upstream: &str) {
    let built = make(name, args);
    assert_eq!(built.exit, 0, "{}", built.stderr);
    let (order, ours) = entries(&built.zip());
    let (up_order, theirs) = entries(&repo().join("tests/data/gnotate").join(upstream));
    assert_eq!(order, up_order, "{name}: entry names and order");
    for (entry, bytes) in &theirs {
        if VOLATILE.contains(&entry.as_str()) {
            continue;
        }
        assert!(ours[entry] == *bytes, "{name}: entry {entry} differs from upstream ({} vs {} bytes)", ours[entry].len(), bytes.len());
    }
    let message = String::from_utf8(ours["sli.var/message.txt"].clone()).unwrap();
    assert!(message.starts_with("created on:20") && message.ends_with('\n'), "{message:?}");
    let args_txt = String::from_utf8(ours["sli.var/args.txt"].clone()).unwrap();
    assert!(args_txt.starts_with("version:slivar-rs "), "{args_txt:?}");
}

#[test]
fn single_field_integer_source() {
    assert_matches_upstream("clinvar", &["-f", "ALLELEID:clinvar_a", "tests/data/gnotate/clinvar_20191007.vcf.gz"], "upstream-clinvar.zip");
}

#[test]
fn indel_source() {
    assert_matches_upstream("indel", &["-f", "AF:gno_af", "tests/data/gnotate/indel-bug.vcf"], "upstream-indel-bug.zip");
}

#[test]
fn several_fields_chromosomes_long_alleles_filters_and_duplicates() {
    assert_matches_upstream(
        "multi-max",
        &["-f", "AF:gno_af", "-f", "AC:gno_ac", "-f", "NH:gno_nh:min:-5", "tests/data/gnotate/src.vcf"],
        "upstream-multi-max.zip",
    );
}

#[test]
fn real_trio_with_float_and_integer_fields() {
    assert_matches_upstream("ashk", &["-f", "AF:ash_af", "-f", "DP:ash_dp", "tests/data/ashk-trio.vcf.gz"], "upstream-ashk.zip");
}

#[test]
fn second_vcf_is_merged_by_chromosome() {
    assert_matches_upstream(
        "two",
        &["-f", "AF_EXAC:exac", "tests/data/gnotate/clinvar_20191007.vcf.gz", "tests/data/ashk-trio.vcf.gz"],
        "upstream-two-vcfs.zip",
    );
}

#[test]
fn nan_defaults_keep_upstream_bit_pattern() {
    assert_matches_upstream("nan", &["-f", "NH:gno_nh:max:nan", "-f", "AF:gno_af:min:nan", "tests/data/gnotate/src.vcf"], "upstream-nan.zip");
}

/// With `sum`, upstream adds the first long allele of each chromosome to
/// itself (its value is doubled). slivar-rs does not; everything else in the
/// archive is identical.
#[test]
fn sum_does_not_double_the_first_long_allele() {
    let built = make("multi-sum", &["-f", "AF:gno_af", "-f", "AC:gno_ac:sum:0", "-f", "NH:gno_nh:min:-5", "tests/data/gnotate/src.vcf"]);
    assert_eq!(built.exit, 0, "{}", built.stderr);
    let (_, ours) = entries(&built.zip());
    let (_, theirs) = entries(&repo().join("tests/data/gnotate/upstream-multi.zip"));
    let longs = "sli.var/1/long-alleles.txt";
    for (entry, bytes) in &theirs {
        if VOLATILE.contains(&entry.as_str()) || entry == longs {
            continue;
        }
        assert!(ours[entry] == *bytes, "entry {entry} differs from upstream");
    }
    let ours_text = String::from_utf8(ours[longs].clone()).unwrap();
    let theirs_text = String::from_utf8(theirs[longs].clone()).unwrap();
    assert!(theirs_text.contains("\tfalse\t0.5|20.0|3.0\n"), "fixture changed: {theirs_text}");
    assert_eq!(ours_text, theirs_text.replace("\tfalse\t0.5|20.0|3.0\n", "\tfalse\t0.5|10.0|3.0\n"));
}

#[test]
fn user_message_is_kept() {
    let built = make("message", &["-f", "AF:gno_af", "-m", "licensed for research use", "tests/data/gnotate/indel-bug.vcf"]);
    assert_eq!(built.exit, 0, "{}", built.stderr);
    let (_, ours) = entries(&built.zip());
    let message = String::from_utf8(ours["sli.var/message.txt"].clone()).unwrap();
    assert!(message.ends_with("licensed for research use\n"), "{message:?}");
}

#[test]
fn failures_leave_no_archive_behind() {
    // `culprit` is a String field: only Integer and Float can be stored.
    let cases: [(&str, Vec<&str>, &str); 5] = [
        ("string-field", vec!["-f", "culprit", "tests/data/ashk-trio.vcf.gz"], "only Integer and Float"),
        ("unknown-field", vec!["-f", "NOPE", "tests/data/ashk-trio.vcf.gz"], "not found in vcf"),
        ("multiallelic", vec!["-f", "DP", "tests/data/gnotate/query.vcf"], "decomposed and normalized"),
        ("no-vcf", vec!["-f", "DP"], "vcf(s) required"),
        // A key holds 28 bits of position; upstream would wrap this onto position 1.
        ("position-limit", vec!["-f", "AF", "tests/data/gnotate/beyond-28-bits.vcf"], "beyond the gnotate format's limit"),
    ];
    for (name, args, expected) in cases {
        let built = make(name, &args);
        assert_eq!(built.exit, 1, "{name}: {}", built.stderr);
        assert!(built.stderr.contains(expected), "{name}: {}", built.stderr);
        assert!(!built.zip().exists(), "{name}: an archive was left behind");
        let leftovers: Vec<_> = fs::read_dir(&built.dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(leftovers.is_empty(), "{name}: files left behind: {leftovers:?}");
    }
}
