//! Differential tests against outputs recorded from upstream slivar 0.3.4
//! (see scripts/make-golden.sh). Each case in tests/golden/cases.txt is either
//! implemented (must match upstream) or pending (must fail loudly).

use flate2::read::GzDecoder;
use std::collections::HashMap;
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

thread_local! {
    /// Environment variables for the case being run (name -> [(VAR, value)]).
    static CASE_ENV: std::cell::RefCell<HashMap<String, Vec<(String, String)>>> = std::cell::RefCell::new(HashMap::new());
}

/// Cases as (name, arguments). A case written `name@VAR=value,VAR2=value`
/// runs with those environment variables set.
fn cases() -> Vec<(String, Vec<String>)> {
    let text = fs::read_to_string(repo().join("tests/golden/cases.txt")).unwrap();
    text.lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| {
            let (spec, args) = l.split_once('|').expect("case line needs name|args");
            let (name, envs) = spec.split_once('@').unwrap_or((spec, ""));
            let envs: Vec<(String, String)> = envs
                .split(',')
                .filter(|e| !e.is_empty())
                .map(|e| {
                    let (k, v) = e.split_once('=').expect("VAR=value");
                    (k.to_string(), v.to_string())
                })
                .collect();
            CASE_ENV.with(|m| m.borrow_mut().insert(name.to_string(), envs));
            (name.to_string(), shlex::split(args).expect("bad quoting in case"))
        })
        .collect()
}

/// Case name -> whether family-expression sample lists are compared as sets.
fn implemented() -> HashMap<String, bool> {
    fs::read_to_string(repo().join("tests/golden/implemented.txt"))
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| {
            let mut parts = l.split_whitespace();
            let name = parts.next().unwrap().to_string();
            let flag = parts.next();
            assert!(matches!(flag, None | Some("family-order")), "unknown flag in implemented.txt: {l}");
            (name, flag.is_some())
        })
        .collect()
}

/// Sort the sample ids inside the INFO values of the given labels.
fn sort_family_lists(vcf: &str, labels: &[String]) -> String {
    vcf.lines()
        .map(|line| {
            if line.starts_with('#') {
                return line.to_string();
            }
            let mut cols: Vec<String> = line.split('\t').map(String::from).collect();
            if cols.len() > 7 {
                cols[7] = cols[7]
                    .split(';')
                    .map(|item| match item.split_once('=') {
                        Some((k, v)) if labels.iter().any(|l| l == k) => {
                            let mut ids: Vec<&str> = v.split(',').collect();
                            ids.sort_unstable();
                            format!("{k}={}", ids.join(","))
                        }
                        _ => item.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(";");
            }
            cols.join("\t")
        })
        .map(|l| l + "\n")
        .collect()
}

fn family_labels(args: &[String]) -> Vec<String> {
    args.windows(2)
        .filter(|w| w[0] == "--family-expr")
        .filter_map(|w| w[1].split_once(':').map(|(name, _)| name.to_string()))
        .collect()
}

/// The subcommand a case runs, from its name: `ch_*` is compound-hets,
/// `tsv_*` is tsv, `dd_*` is duo-del, `ddc_*` is ddc, anything else is expr.
fn subcommand(name: &str) -> &'static str {
    if name.starts_with("ch_") {
        "compound-hets"
    } else if name.starts_with("tsv_") {
        "tsv"
    } else if name.starts_with("ddc_") {
        "ddc"
    } else if name.starts_with("dd_") {
        "duo-del"
    } else {
        "expr"
    }
}

/// The data block of a ddc page; the rest is a fixed template.
fn ddc_data(html: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for line in html.lines() {
        inside |= line.contains("var variant_infos = ");
        if inside {
            out.push_str(line);
            out.push('\n');
            if line.contains("</script>") {
                break;
            }
        }
    }
    out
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
    let sub = subcommand(name);
    let mut command = Command::new(env!("CARGO_BIN_EXE_slivar-rs"));
    command.current_dir(repo()).arg(sub).args(args);
    // duo-del writes its table to stdout and ddc writes a page; the others take -o.
    match sub {
        "duo-del" => {}
        "ddc" => {
            command.arg("--html").arg(&out_vcf);
        }
        _ => {
            command.arg("-o").arg(&out_vcf).env("SLIVAR_SUMMARY_FILE", &summary);
        }
    }
    let output = command.envs(CASE_ENV.with(|m| m.borrow().get(name).cloned().unwrap_or_default())).output().unwrap();
    let written = match sub {
        "duo-del" => Some(String::from_utf8_lossy(&output.stdout).into_owned()),
        "ddc" => fs::read_to_string(&out_vcf).ok().map(|html| ddc_data(&html)),
        _ => fs::read_to_string(&out_vcf).ok(),
    };
    let run = Run {
        exit: output.status.code().unwrap_or(-1),
        vcf: written.filter(|s| !s.is_empty()),
        summary: fs::read_to_string(&summary).ok(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    let _ = fs::remove_dir_all(&tmp);
    run
}

/// Compare one case with upstream. Returns a description of the first difference.
fn compare_case(name: &str, args: &[String], family_order: bool) -> Result<(), String> {
    compare_with(name, name, args, family_order, false)
}

/// Lines of a VCF from the column header on: the `##` lines quote the
/// command line and the expression text.
fn records(vcf: &str) -> String {
    vcf.lines().filter(|l| !l.starts_with("##")).map(|l| format!("{l}\n")).collect()
}

/// Run case `run_name` and compare it with the outputs recorded for `name`.
fn compare_with(run_name: &str, name: &str, args: &[String], family_order: bool, records_only: bool) -> Result<(), String> {
    let expected_dir = repo().join("tests/golden/expected");
    let run = run_case(run_name, args);
    let want_exit: i32 = fs::read_to_string(expected_dir.join(format!("{name}.exit"))).unwrap().trim().parse().unwrap();
    if run.exit != want_exit {
        return Err(format!("exit code {} instead of {want_exit}; stderr:\n{}", run.exit, tail(&run.stderr)));
    }
    let tsv_path = expected_dir.join(format!("{name}.tsv"));
    if tsv_path.exists() && want_exit == 0 {
        let want = fs::read_to_string(&tsv_path).unwrap();
        let Some(got) = run.vcf else { return Err("no table written".into()) };
        return first_difference("table", &want, &got);
    }
    let vcf_path = expected_dir.join(format!("{name}.vcf.gz"));
    if !vcf_path.exists() && want_exit == 0 && run.vcf.is_some() {
        return Err("a VCF was written where upstream wrote none".into());
    }
    if !expected_dir.join(format!("{name}.summary")).exists() && want_exit == 0 && run.summary.is_some() {
        return Err("a summary was written where upstream wrote none".into());
    }
    if vcf_path.exists() && want_exit == 0 {
        let want = read_gz(&vcf_path);
        let Some(got) = run.vcf else { return Err("no VCF written".into()) };
        if records_only {
            first_difference("VCF records", &records(&want), &records(&got))?;
        } else if family_order {
            let labels = family_labels(args);
            first_difference("VCF", &sort_family_lists(&want, &labels), &sort_family_lists(&got, &labels))?;
        } else {
            first_difference("VCF", &want, &got)?;
        }
    }
    let summary_path = expected_dir.join(format!("{name}.summary"));
    if summary_path.exists() {
        let want = fs::read_to_string(&summary_path).unwrap();
        let Some(got) = run.summary else { return Err("no summary written".into()) };
        first_difference("summary", &want, &got)?;
    }
    Ok(())
}

fn tail(s: &str) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(12)..].join("\n")
}

/// Name the first differing line, so a failure points at one variant instead
/// of dumping two multi-megabyte strings.
fn first_difference(what: &str, expected: &str, actual: &str) -> Result<(), String> {
    let (mut e, mut a) = (expected.lines(), actual.lines());
    let mut line = 0;
    loop {
        line += 1;
        match (e.next(), a.next()) {
            // `lines()` hides a missing final newline or a stray carriage return.
            (None, None) if expected == actual => return Ok(()),
            (None, None) => return Err(format!("{what} differs only in line endings or the final newline")),
            (x, y) if x == y => continue,
            (x, y) => {
                let clip = |v: Option<&str>| v.map(|t| t.chars().take(600).collect::<String>());
                return Err(format!("{what} differs at line {line}\n  upstream:  {:?}\n  slivar-rs: {:?}", clip(x), clip(y)));
            }
        }
    }
}

#[test]
fn implemented_cases_match_upstream() {
    let done = implemented();
    let mut failures = Vec::new();
    let mut checked = 0;
    for (name, args) in cases() {
        let Some(&family_order) = done.get(&name) else {
            continue;
        };
        if let Err(msg) = compare_case(&name, &args, family_order) {
            failures.push(format!("case {name}: {msg}"));
        }
        checked += 1;
    }
    assert_eq!(checked, done.len(), "implemented.txt names a case missing from cases.txt");
    assert!(failures.is_empty(), "{} of {checked} golden cases differ from upstream:\n\n{}", failures.len(), failures.join("\n\n"));
}

/// Python expressions and the Python functions file must select exactly the
/// variants the equivalent JavaScript selects in upstream slivar.
#[test]
fn python_cases_match_the_javascript_cases() {
    let text = fs::read_to_string(repo().join("tests/golden/py-cases.txt")).unwrap();
    let mut failures = Vec::new();
    let mut checked = 0;
    for line in text.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
        let mut parts = line.splitn(3, '|');
        let (spec, js_case, args) = (parts.next().unwrap(), parts.next().expect("name|js case|args"), parts.next().expect("name|js case|args"));
        let (name, envs) = spec.split_once('@').unwrap_or((spec, ""));
        let envs: Vec<(String, String)> = envs.split(',').filter(|e| !e.is_empty()).map(|e| e.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).expect("VAR=value")).collect();
        CASE_ENV.with(|m| m.borrow_mut().insert(name.to_string(), envs));
        let args = shlex::split(args).expect("bad quoting in case");
        assert!(args.iter().any(|a| a == "--py" || a == "--expr-lang"), "{name} does not use Python");
        if let Err(msg) = compare_with(name, js_case, &args, false, true) {
            failures.push(format!("case {name} (JavaScript case {js_case}): {msg}"));
        }
        checked += 1;
    }
    assert!(checked >= 50, "only {checked} Python cases found");
    assert!(failures.is_empty(), "{} of {checked} Python cases differ:\n\n{}", failures.len(), failures.join("\n\n"));
}

/// Every JavaScript `expr` case must give upstream's output when run in the
/// fallback engine (QuickJS) too, apart from the cases listed in
/// quickjs-known-differences.txt.
#[test]
fn quickjs_engine_matches_upstream() {
    let known: Vec<String> = fs::read_to_string(repo().join("tests/golden/quickjs-known-differences.txt"))
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| l.split_whitespace().next().unwrap().to_string())
        .collect();
    let mut failures = Vec::new();
    let mut checked = 0;
    for (name, args) in cases() {
        if subcommand(&name) != "expr" {
            continue;
        }
        let mut args = args;
        args.extend(["--js-engine".to_string(), "quickjs".to_string()]);
        let run_name = format!("{name}__quickjs");
        CASE_ENV.with(|m| {
            let envs = m.borrow().get(&name).cloned().unwrap_or_default();
            m.borrow_mut().insert(run_name.clone(), envs);
        });
        let result = compare_with(&run_name, &name, &args, false, true);
        match (result, known.contains(&name)) {
            (Err(msg), false) => failures.push(format!("case {name}: {msg}")),
            (Ok(()), true) => failures.push(format!("case {name}: listed as a known difference but matches")),
            _ => {}
        }
        checked += 1;
    }
    assert!(checked >= 90, "only {checked} cases found");
    assert!(failures.is_empty(), "{} of {checked} cases differ under QuickJS:\n\n{}", failures.len(), failures.join("\n\n"));
}

#[test]
fn pending_cases_fail_loudly() {
    let done = implemented();
    for (name, args) in cases() {
        if done.contains_key(&name) {
            continue;
        }
        let run = run_case(&name, &args);
        assert_ne!(run.exit, 0, "case {name}: pending feature must not exit 0");
        assert!(run.vcf.is_none(), "case {name}: pending feature must not write a VCF");
    }
}

#[test]
fn pass_through_keeps_every_record_of_a_bgzipped_vcf() {
    let args = ["-v", "tests/data/ashk-trio.vcf.gz", "--ped", "tests/data/ashk-trio.ped"].map(String::from);
    let run = run_case("passthrough", &args);
    assert_eq!(run.exit, 0, "{}", run.stderr);
    let records = run.vcf.unwrap().lines().filter(|l| !l.starts_with('#')).count();
    assert_eq!(records, 9940);
}

/// Without a consequence field upstream's rows have three cells more than
/// the header. slivar-rs keeps rows and header aligned (see docs/differences-from-upstream.md).
#[test]
fn tsv_without_csq_field_lines_up_with_its_header() {
    let args = ["-s", "denovo", "-i", "DP", "--ped", "tests/data/ashk-trio.ped", "tests/data/comphet/with-bcsq.vcf"].map(String::from);
    let run = run_case("tsv_aligned", &args);
    assert_eq!(run.exit, 0, "{}", run.stderr);
    let table = run.vcf.unwrap();
    let mut lines = table.lines();
    let columns = lines.next().unwrap().split('\t').count();
    assert_eq!(columns, 9);
    let rows: Vec<&str> = lines.collect();
    assert_eq!(rows.len(), 4);
    for row in rows {
        assert_eq!(row.split('\t').count(), columns, "{row}");
    }
}

fn tsv_rows(vcf: &str, name: &str) -> Vec<Vec<String>> {
    let args = ["-s", "kids", "-c", "BCSQ", "-i", "AF", "--ped", "tests/data/comphet/trio.ped", vcf].map(String::from);
    let run = run_case(name, &args);
    assert_eq!(run.exit, 0, "{}", run.stderr);
    run.vcf.unwrap().lines().skip(1).map(|l| l.split('\t').map(String::from).collect()).collect()
}

/// Depth, allele balance and GQ where upstream prints wrong numbers
/// (docs/differences-from-upstream.md): one AD value per allele, `.` for missing.
#[test]
fn tsv_depths_are_correct_where_upstream_is_not() {
    let rows = tsv_rows("tests/data/comphet/depth-corner-cases.vcf", "tsv_depths");
    let cells = |r: usize| (rows[r][3].as_str(), rows[r][8].as_str(), rows[r][9].as_str(), rows[r][10].as_str());
    // Three alleles: AD kid 10,5,7; dad 100,0,50; mom 20,30,0.
    assert_eq!(cells(0), ("1:100:A:T,G", "22,150,50", "0.545455,0.333333,0.6", "30.0,40.0,50.0"));
    // Dad has neither AD nor GQ.
    assert_eq!(cells(3), ("1:200:A:T", "15,.,9", "0.333333,.,1", "30.0,.,7.0"));
    // No sample has AD.
    assert_eq!(cells(5), ("1:300:A:T", ".,.,.", ".,.,.", "30.0,1.0,7.0"));
    // No GT: genotype is unknown, depths are still reported.
    assert_eq!((rows[6][4].as_str(), rows[6][8].as_str()), (".,.,.", "7,10,12"));
    // A negative NaN prints as upstream prints it.
    assert_eq!(rows[7][5], "nan");
}

/// bcftools csq writes `@position` for a consequence described at another
/// record. Upstream crashes on it; slivar-rs leaves the entry out.
#[test]
fn tsv_skips_incomplete_consequence_entries() {
    let rows = tsv_rows("tests/data/comphet/bcsq-back-reference.vcf", "tsv_backref");
    assert_eq!(rows[0].last().unwrap(), "G1/missense/T1");
}

/// A missing QUAL or INFO value: upstream writes `nan`, which is not
/// JavaScript and breaks the page. slivar-rs writes `NaN`.
#[test]
fn ddc_writes_missing_numbers_as_javascript_nan() {
    let args = ["--chrom", "*", "--info-fields", "QUAL,DP", "--fmt-fields", "GQ", "tests/data/duo/trios10.vcf", "tests/data/duo/trios10.ped"].map(String::from);
    let run = run_case("ddc_nan", &args);
    assert_eq!(run.exit, 0, "{}", run.stderr);
    let data = run.vcf.unwrap();
    assert!(data.contains("QUAL:[NaN,NaN,1234.5"), "{}", &data[..300.min(data.len())]);
    assert!(!data.contains("nan"));
}

/// A record without GT is skipped; upstream reuses the previous record's
/// genotypes and counts one site more inside the call on chromosome 2.
#[test]
fn duo_del_skips_records_without_genotypes() {
    let args = ["-p", "tests/data/duo/record-without-gt.ped", "-s", "1", "-S", "1", "tests/data/duo/record-without-gt.vcf"].map(String::from);
    let run = run_case("dd_no_gt", &args);
    assert_eq!(run.exit, 0, "{}", run.stderr);
    let table = run.vcf.unwrap();
    assert!(table.contains("2\t151501\t419343\t3\t15\tk1b\tm1\t0.863\t1.339\t0\t7\t0\t2\n"), "{table}");
}

fn ddc_page(name: &str, fields: &[&str], vcf: &str, ped: &str) -> String {
    let mut args: Vec<String> = vec!["--chrom".into(), "*".into()];
    args.extend(fields.iter().map(|s| s.to_string()));
    args.extend([vcf.to_string(), ped.to_string()]);
    let run = run_case(name, &args);
    assert_eq!(run.exit, 0, "{}", run.stderr);
    run.vcf.unwrap()
}

/// With more than four trios the first four in VCF order are used, every
/// run (upstream draws four at random).
#[test]
fn ddc_uses_the_first_four_trios() {
    let page = || ddc_page("ddc_many", &["--fmt-fields", "GQ"], "tests/data/duo/many-trios.vcf", "tests/data/duo/many-trios.ped");
    let first = page();
    assert_eq!(first.matches("sample_id: ").count(), 4);
    assert_eq!(first, page());
}

/// Without a trio the page still holds valid JavaScript (`[]`, upstream `]`).
#[test]
fn ddc_without_trios_writes_an_empty_list() {
    let page = ddc_page("ddc_none", &["--fmt-fields", "GQ"], "tests/data/duo/trios5.vcf", "tests/data/duo/no-trio.ped");
    assert!(page.contains("var trios = [];"), "{page}");
}

/// A sample without PL: GQ derived from PL is the missing-integer marker,
/// where upstream prints 1 from arithmetic on that marker.
#[test]
fn ddc_gq_from_missing_pl_is_marked_missing() {
    let page = ddc_page("ddc_pl", &["--fmt-fields", "GQ"], "tests/data/duo/missing-pl.vcf", "tests/data/duo/trio.ped");
    assert!(page.contains("GQ:[30,-2147483648]"), "{page}");
}

fn exit_code(args: &[&str]) -> i32 {
    Command::new(env!("CARGO_BIN_EXE_slivar-rs")).current_dir(repo()).args(args).output().unwrap().status.code().unwrap_or(-1)
}

/// Exit codes of calls without arguments and of usage errors, as upstream.
#[test]
fn exit_codes_without_arguments_follow_upstream() {
    assert_eq!(exit_code(&[]), 1);
    for sub in ["expr", "make-gnotate", "ddc"] {
        assert_eq!(exit_code(&[sub]), 0, "{sub}");
    }
    for sub in ["compound-hets", "tsv", "duo-del"] {
        assert_eq!(exit_code(&[sub]), 1, "{sub}");
    }
    assert_eq!(exit_code(&["tsv", "--no-such-option"]), 1);
    assert_eq!(exit_code(&["no-such-command"]), 1);
}

/// A flag written with a value (`DB=1`) is not set, in tsv as in upstream.
#[test]
fn tsv_ignores_a_flag_written_with_a_value() {
    let args = ["-s", "kids", "-i", "DB", "--ped", "tests/data/duo/trio.ped", "tests/data/duo/flag-with-value-tsv.vcf"].map(String::from);
    let run = run_case("tsv_flag", &args);
    assert_eq!(run.exit, 0, "{}", run.stderr);
    let table = run.vcf.unwrap();
    let cells: Vec<&str> = table.lines().skip(1).map(|l| l.split('\t').nth(5).unwrap()).collect();
    assert_eq!(cells, ["DB", ""]);
}

/// A filter whose name is not UTF-8 still filters: duo-del must not take
/// the record for a passing one.
#[test]
fn a_filter_name_that_is_not_utf8_is_still_a_filter() {
    let args = ["-p", "tests/data/duo/latin1-filter.ped", "-s", "1", "-S", "1", "tests/data/duo/latin1-filter.vcf"].map(String::from);
    let run = run_case("dd_latin1", &args);
    assert_eq!(run.exit, 0, "{}", run.stderr);
    let want = fs::read_to_string(repo().join("tests/data/duo/latin1-filter.expected")).unwrap();
    assert_eq!(run.vcf.unwrap(), want);
}

/// A sample id that is not UTF-8 is found in the VCF; its odd byte is
/// replaced in the output (docs/differences-from-upstream.md).
#[test]
fn a_sample_id_that_is_not_utf8_is_matched() {
    let args = ["-p", "tests/data/duo/latin1-sample.ped", "-s", "1", "-S", "1", "tests/data/duo/latin1-sample.vcf"].map(String::from);
    let run = run_case("dd_latin1_sample", &args);
    assert_eq!(run.exit, 0, "{}", run.stderr);
    let want = fs::read_to_string(repo().join("tests/data/duo/latin1-sample.expected")).unwrap();
    assert_eq!(run.vcf.unwrap(), want);
}

/// The harness itself must notice a wrong answer: a deliberately altered
/// expression has to produce a difference from the recorded upstream output.
#[test]
fn harness_detects_a_changed_expression() {
    let (_, args) = cases().into_iter().find(|(n, _)| n == "sample_expressions").unwrap();
    let altered: Vec<String> = args.iter().map(|a| a.replace("sample.DP > 800", "sample.DP > 801")).collect();
    assert_ne!(args, altered);
    assert!(compare_case("sample_expressions", &altered, false).is_err());
}

/// One probe run: did it exit 0, and what did it select.
fn run_probe(expr: &str, sample_mode: bool, engine: &str, tmp: &Path) -> (bool, String) {
    let out = tmp.join("o.vcf");
    let summary = tmp.join("s.txt");
    let _ = fs::remove_file(&out);
    let _ = fs::remove_file(&summary);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_slivar-rs"));
    cmd.current_dir(repo()).args(["expr", "--js-engine", engine, "-v", "tests/data/review/base.vcf"]).env("SLIVAR_QUIET", "1");
    if sample_mode {
        cmd.args(["--ped", "tests/data/review/base.ped", "--sample-expr", &format!("p:{expr}")]).env("SLIVAR_SUMMARY_FILE", &summary);
    } else {
        cmd.args(["--info", expr]);
    }
    let ok = cmd.arg("-o").arg(&out).output().unwrap().status.success();
    if !ok {
        return (false, String::new());
    }
    let result = if sample_mode {
        fs::read_to_string(&summary).unwrap_or_default().lines().skip(1).map(|l| l.replace('\t', "=") + " ").collect()
    } else {
        fs::read_to_string(&out)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| {
                let mut c = l.split('\t');
                format!("{}:{} ", c.next().unwrap(), c.next().unwrap())
            })
            .collect()
    };
    (true, result)
}

/// 525 JavaScript expressions, checked two ways against what upstream slivar
/// does (recorded by scripts/make-js-probes.sh):
///
/// - as an `--info` filter, comparing the records written;
/// - as a `--sample-expr`, comparing per-sample counts. An expression that
///   throws passes the variant in `--info` but matches nothing here, so this
///   mode tells "true" apart from "raised an error".
///
/// Accepted differences are listed, with their kind, in
/// `js-probes-known-differences.txt`; anything else must be identical.
fn check_probes(sample_mode: bool) {
    let dir = repo().join("tests/golden");
    let probes = fs::read_to_string(dir.join("js-probes.txt")).unwrap();
    let expected = fs::read_to_string(dir.join(if sample_mode { "js-probes.sample.expected" } else { "js-probes.expected" })).unwrap();
    let known: HashMap<String, String> = fs::read_to_string(dir.join("js-probes-known-differences.txt"))
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .map(|l| {
            let (kind, expr) = l.split_once('\t').expect("kind<TAB>expression");
            (expr.to_string(), kind.to_string())
        })
        .collect();
    assert_eq!(probes.lines().count(), expected.lines().count());

    let tmp = std::env::temp_dir().join(format!("slivar-rs-probes-{}-{sample_mode}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();
    let mut failures = Vec::new();
    let mut seen_known = 0;
    for (expr, want) in probes.lines().zip(expected.lines()) {
        let (want_code, want_result) = want.split_once('\t').unwrap();
        let upstream_ok = want_code == "0";
        let (ok, result) = run_probe(expr, sample_mode, "native", &tmp);
        let same = ok == upstream_ok && (!ok || result == want_result);
        match known.get(expr).map(String::as_str) {
            Some("loud") => {
                seen_known += 1;
                if ok {
                    failures.push(format!("listed as loud but slivar-rs accepted it: {expr}"));
                }
            }
            Some("superset") => {
                seen_known += 1;
                if upstream_ok || !ok {
                    failures.push(format!("listed as superset but that no longer holds: {expr}"));
                }
            }
            Some("extension") => {
                seen_known += 1;
                // Upstream throws at run time; an --info filter tolerates that, so only
                // the per-sample results may differ.
                if !ok || (!sample_mode && !same) {
                    failures.push(format!("listed as extension but that no longer holds: {expr}"));
                }
            }
            Some(other) => panic!("unknown kind {other} for {expr}"),
            None => {
                if !same {
                    failures.push(format!("{expr}\n   upstream: exit {want_code} [{want_result}]\n   slivar-rs: {} [{result}]", if ok { "exit 0" } else { "error" }));
                }
            }
        }
    }
    let _ = fs::remove_dir_all(&tmp);
    assert_eq!(seen_known, known.len(), "a known difference names a probe that is not in js-probes.txt");
    assert!(failures.is_empty(), "{} probes differ from upstream:\n{}", failures.len(), failures.join("\n"));
}

/// The same probes in the fallback engine. QuickJS implements a newer
/// JavaScript than upstream's engine, so only the probes upstream accepts
/// are compared; they must give upstream's result.
fn check_probes_quickjs(sample_mode: bool) {
    let dir = repo().join("tests/golden");
    let probes = fs::read_to_string(dir.join("js-probes.txt")).unwrap();
    let expected = fs::read_to_string(dir.join(if sample_mode { "js-probes.sample.expected" } else { "js-probes.expected" })).unwrap();
    let known: Vec<String> = fs::read_to_string(dir.join("js-probes-quickjs-known-differences.txt")).unwrap().lines().filter(|l| !l.starts_with('#') && !l.is_empty()).map(String::from).collect();
    let tmp = std::env::temp_dir().join(format!("slivar-rs-qprobes-{}-{sample_mode}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();
    let mut failures = Vec::new();
    let mut compared = 0;
    for (expr, want) in probes.lines().zip(expected.lines()) {
        let (want_code, want_result) = want.split_once('\t').unwrap();
        if want_code != "0" || known.iter().any(|k| k == expr) {
            continue;
        }
        compared += 1;
        let (ok, result) = run_probe(expr, sample_mode, "quickjs", &tmp);
        if !ok || result != want_result {
            failures.push(format!("{expr}\n   upstream: [{want_result}]\n   quickjs: {} [{result}]", if ok { "exit 0" } else { "error" }));
        }
    }
    let _ = fs::remove_dir_all(&tmp);
    assert!(compared > 400, "only {compared} probes compared");
    assert!(failures.is_empty(), "{} of {compared} probes differ from upstream under QuickJS:\n{}", failures.len(), failures.join("\n"));
}

#[test]
fn javascript_probes_match_upstream_in_quickjs_as_info_filters() {
    check_probes_quickjs(false);
}

#[test]
fn javascript_probes_match_upstream_in_quickjs_as_sample_expressions() {
    check_probes_quickjs(true);
}

#[test]
fn javascript_probes_match_upstream_as_info_filters() {
    check_probes(false);
}

#[test]
fn javascript_probes_match_upstream_as_sample_expressions() {
    check_probes(true);
}

/// A bgzipped VCF cut short must be an error when read through its index.
/// Upstream stops quietly and exits 0 with part of the variants; slivar-rs
/// deliberately does not copy that.
#[test]
fn truncated_input_with_region_is_an_error() {
    let tmp = std::env::temp_dir().join(format!("slivar-rs-truncated-{}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();
    let full = fs::read(repo().join("tests/data/ashk-trio.vcf.gz")).unwrap();
    let cut = tmp.join("cut.vcf.gz");
    fs::write(&cut, &full[..300_000]).unwrap();
    fs::copy(repo().join("tests/data/ashk-trio.vcf.gz.csi"), tmp.join("cut.vcf.gz.csi")).unwrap();
    let out = tmp.join("o.vcf");
    let output = Command::new(env!("CARGO_BIN_EXE_slivar-rs"))
        .current_dir(repo())
        .args(["expr", "--ped", "tests/data/ashk-trio.ped", "--trio", "x:kid.het", "--region", "1", "-v"])
        .arg(&cut)
        .arg("-o")
        .arg(&out)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let _ = fs::remove_dir_all(&tmp);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("truncated or corrupt"), "{stderr}");
}
