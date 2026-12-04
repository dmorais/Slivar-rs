//! Differential tests against outputs recorded from upstream slivar 0.3.4
//! (see scripts/make-golden.sh). Each case in tests/golden/cases.txt is either
//! implemented (must match upstream) or pending (must fail loudly).

use flate2::read::GzDecoder;
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_gz(path: &Path) -> String {
    let mut s = String::new();
    GzDecoder::new(fs::File::open(path).unwrap())
        .read_to_string(&mut s)
        .unwrap();
    s
}

fn cases() -> Vec<(String, Vec<String>)> {
    let text = fs::read_to_string(repo().join("tests/golden/cases.txt")).unwrap();
    text.lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| {
            let (name, args) = l.split_once('|').expect("case line needs name|args");
            (name.to_string(), shlex::split(args).expect("bad quoting in case"))
        })
        .collect()
}

fn implemented() -> HashSet<String> {
    fs::read_to_string(repo().join("tests/golden/implemented.txt"))
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| l.trim().to_string())
        .collect()
}

struct Run {
    exit: i32,
    vcf: Option<String>,
    summary: Option<String>,
    stderr: String,
}

fn run_case(name: &str, args: &[String]) -> Run {
    let tmp = std::env::temp_dir().join(format!("slivar-rs-golden-{}-{name}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();
    let out_vcf = tmp.join("out.vcf");
    let summary = tmp.join("summary.txt");
    let output = Command::new(env!("CARGO_BIN_EXE_slivar-rs"))
        .current_dir(repo())
        .arg("expr")
        .args(args)
        .arg("-o")
        .arg(&out_vcf)
        .env("SLIVAR_SUMMARY_FILE", &summary)
        .output()
        .unwrap();
    let run = Run {
        exit: output.status.code().unwrap_or(-1),
        vcf: fs::read_to_string(&out_vcf).ok().filter(|s| !s.is_empty()),
        summary: fs::read_to_string(&summary).ok(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    let _ = fs::remove_dir_all(&tmp);
    run
}

/// Report the first differing line, so a failure names the variant instead of
/// dumping two multi-megabyte strings.
fn assert_same_lines(case: &str, what: &str, expected: &str, actual: &str) {
    let (mut e, mut a) = (expected.lines(), actual.lines());
    let mut line = 0;
    loop {
        line += 1;
        match (e.next(), a.next()) {
            (None, None) => return,
            (x, y) if x == y => continue,
            (x, y) => panic!(
                "case {case}: {what} differs at line {line}\n  upstream: {:?}\n  slivar-rs: {:?}",
                x, y
            ),
        }
    }
}

#[test]
fn implemented_cases_match_upstream() {
    let done = implemented();
    let expected_dir = repo().join("tests/golden/expected");
    let mut checked = 0;
    for (name, args) in cases() {
        if !done.contains(&name) {
            continue;
        }
        let run = run_case(&name, &args);
        let want_exit: i32 = fs::read_to_string(expected_dir.join(format!("{name}.exit")))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(run.exit, want_exit, "case {name}: exit code; stderr:\n{}", run.stderr);

        let vcf_path = expected_dir.join(format!("{name}.vcf.gz"));
        if vcf_path.exists() {
            let want = read_gz(&vcf_path);
            let got = run.vcf.unwrap_or_else(|| panic!("case {name}: no VCF written"));
            assert_same_lines(&name, "VCF", &want, &got);
        }
        let summary_path = expected_dir.join(format!("{name}.summary"));
        if summary_path.exists() {
            let want = fs::read_to_string(&summary_path).unwrap();
            let got = run.summary.unwrap_or_else(|| panic!("case {name}: no summary written"));
            assert_same_lines(&name, "summary", &want, &got);
        }
        checked += 1;
    }
    assert_eq!(checked, done.len(), "implemented.txt names a case missing from cases.txt");
}

#[test]
fn pending_cases_fail_loudly() {
    let done = implemented();
    for (name, args) in cases() {
        if done.contains(&name) {
            continue;
        }
        let run = run_case(&name, &args);
        assert_ne!(run.exit, 0, "case {name}: pending feature must not exit 0");
        assert!(run.vcf.is_none(), "case {name}: pending feature must not write a VCF");
    }
}

#[test]
fn pass_through_keeps_every_record_of_a_bgzipped_vcf() {
    let run = run_case(
        "passthrough",
        &["-v".to_string(), "tests/data/ashk-trio.vcf.gz".to_string()],
    );
    assert_eq!(run.exit, 0, "{}", run.stderr);
    let records = run.vcf.unwrap().lines().filter(|l| !l.starts_with('#')).count();
    assert_eq!(records, 9940);
}
