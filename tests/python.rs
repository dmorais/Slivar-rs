//! The Python front end against CPython: every probe in tests/python/probes.txt
//! was evaluated by CPython (scripts/make-py-probes.py wrote probes.expected)
//! and must give the same result in slivar-rs, except for the probes listed in
//! probes-known-differences.txt.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn eval(args: &[&str]) -> (i32, Vec<String>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_slivar-rs")).current_dir(repo()).arg("eval").args(args).output().unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).lines().map(String::from).collect(), String::from_utf8_lossy(&out.stderr).into_owned())
}

enum Known {
    Unsupported,
    Differs(String),
}

#[test]
fn python_probes_match_cpython() {
    let dir = repo().join("tests/python");
    let probes: Vec<String> = fs::read_to_string(dir.join("probes.txt")).unwrap().lines().filter(|l| !l.trim().is_empty() && !l.starts_with('#')).map(String::from).collect();
    let expected: Vec<String> = fs::read_to_string(dir.join("probes.expected")).unwrap().lines().map(String::from).collect();
    assert_eq!(probes.len(), expected.len(), "probes.expected is out of date: run scripts/make-py-probes.py");
    assert!(probes.len() >= 300);
    let mut known: HashMap<String, Known> = HashMap::new();
    for line in fs::read_to_string(dir.join("probes-known-differences.txt")).unwrap().lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
        let mut cols = line.splitn(3, '\t');
        let (kind, probe) = (cols.next().unwrap(), cols.next().expect("kind<TAB>probe").to_string());
        let entry = match kind {
            "unsupported" => Known::Unsupported,
            "differs" => Known::Differs(cols.next().expect("differs needs a result").to_string()),
            other => panic!("unknown kind {other}"),
        };
        assert!(probes.contains(&probe), "known difference names no probe: {probe}");
        known.insert(probe, entry);
    }

    let (code, got, stderr) = eval(&["--py", "tests/python/functions.py", "-f", "tests/python/probes.txt"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(got.len(), probes.len(), "one result line per probe");
    let mut failures = Vec::new();
    for ((probe, want), got) in probes.iter().zip(&expected).zip(&got) {
        let ok = match known.get(probe) {
            Some(Known::Unsupported) => got.starts_with("ERROR") && got.contains("not supported"),
            Some(Known::Differs(result)) => got == result,
            // An error must be of the same kind; the wording is CPython's own.
            None if want.starts_with("ERROR") => got.starts_with(want.as_str()),
            None => got == want,
        };
        if !ok {
            failures.push(format!("{probe}\n   CPython:   {want}\n   slivar-rs: {got}"));
        }
    }
    assert!(failures.is_empty(), "{} of {} probes differ from CPython:\n{}", failures.len(), probes.len(), failures.join("\n"));
}

/// Anything outside the accepted subset is refused when the file is loaded,
/// with the line number, before any variant is read.
#[test]
fn unsupported_python_is_refused_at_load_time() {
    let dir = std::env::temp_dir().join(format!("slivar-rs-py-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let cases = [
        ("import os\n", "line 1", "import"),
        ("def f(x):\n    return x\n\nclass A:\n    pass\n", "line 4", "classes"),
        ("def f(x):\n    try:\n        return 1\n    except ValueError:\n        return 2\n", "line 2", "try/except"),
        ("def f(*args):\n    return args\n", "line 1", "*args"),
        ("def f(x):\n    with open(x) as fh:\n        return 1\n", "line 2", "with"),
        ("def gen(xs):\n    for x in xs:\n        yield x\n", "line 3", "yield"),
        ("def f(x):\n    global y\n    y = x\n", "line 2", "global"),
        ("def f(x, cache=[]):\n    return cache\n", "line 1", "default value"),
        ("def f(x):\n    return x.nope()\n", "line 2", ".nope()"),
        ("def len(x):\n    return 0\n", "line 1", "built-in"),
        ("x = 2 ** 60 + 12345678901234567890\n", "line 1", "2**53"),
        ("def f(xs):\n    return {x: 1 for x in xs}\n", "line 2", "dictionary comprehensions"),
        ("def f(x):\n    return math.sqrt(x)\n", "line 2", "import math"),
        ("def f(x):\n  if x:\n    return 1\n   return 2\n", "line 4", "syntax error"),
        ("def f(x):\n    return f\"{x:x}\"\n", "line 2", "format type 'x'"),
        ("def f(x):\n    return \"%d\" % x\n", "line 2", "string formatting"),
        ("def f(s):\n    return s.find(\"a\", 2)\n", "line 2", ".find() with 2 argument(s)"),
        ("def f(xs):\n    return sorted(xs, key=str.lower)\n", "line 2", "str.lower"),
        ("def f(x):\n    return parseInt(x)\n", "line 2", "JavaScript"),
        ("def f(e):\n    raise e\n", "line 2", "raise"),
        ("def dict():\n    return 5\n", "line 1", "built-in"),
        ("def filter(x):\n    return x\n", "line 1", "built-in"),
    ];
    for (i, (source, line, what)) in cases.iter().enumerate() {
        let path = dir.join(format!("case{i}.py"));
        fs::write(&path, source).unwrap();
        let (code, out, stderr) = eval(&["--py", path.to_str().unwrap(), "1"]);
        assert_eq!(code, 1, "{source}");
        assert!(out.is_empty(), "nothing is evaluated after a refused file: {out:?}");
        assert!(stderr.contains(line) && stderr.contains(what), "source:\n{source}\nmessage: {stderr}");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// Sizes are bounded: an absurd request is an error, not an abort.
#[test]
fn runaway_sizes_are_errors() {
    for (expression, what) in [
        ("'a' * 10 ** 18", "MemoryError"),
        ("[0] * 10 ** 18", "MemoryError"),
        ("'a'.zfill(10 ** 12)", "MemoryError"),
        ("list(range(10 ** 12))", "MemoryError"),
        ("too_deep(0)", "RecursionError"),
        ("cyclic() == cyclic()", "RecursionError"),
        ("cyclic() in [cyclic()]", "RecursionError"),
        ("str(['a' * 10 ** 8] * 4)", "MemoryError"),
        ("len(list('a' * 10 ** 8))", "MemoryError"),
        ("len(('a ' * 5 * 10 ** 7).split())", "MemoryError"),
        ("deep(60000) == deep(60000)", "RecursionError"),
    ] {
        let (code, out, stderr) = eval(&["--py", "tests/python/functions.py", expression]);
        assert_eq!(code, 0, "{expression}: {stderr}");
        assert!(out[0].starts_with(&format!("ERROR: {what}")), "{expression}: {out:?}");
    }
}

/// A dictionary is bounded, so filling one in a loop ends with an error.
#[test]
fn dictionaries_are_bounded() {
    let dir = std::env::temp_dir().join(format!("slivar-rs-pyd-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("d.py");
    fs::write(&path, "def fill(n):\n    d = {}\n    for i in range(n):\n        d[str(i)] = i\n    return len(d)\n").unwrap();
    let (code, out, stderr) = eval(&["--py", path.to_str().unwrap(), "fill(1000)", "fill(60000)"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(out[0], "1000");
    assert!(out[1].starts_with("ERROR: MemoryError"), "{out:?}");
    let _ = fs::remove_dir_all(&dir);
}

/// The shipped Python functions are also valid CPython and load in slivar-rs.
#[test]
fn shipped_python_functions_load() {
    let (code, out, stderr) = eval(&["--py", "py/slivar-functions.py", "config['min_GQ']", "len(config)"]);
    assert_eq!((code, out), (0, vec!["20".to_string(), "5".to_string()]), "{stderr}");
}

/// JavaScript and Python function files share one set of globals.
#[test]
fn javascript_and_python_functions_can_be_mixed() {
    let (code, out, stderr) = eval(&["--js", "tests/python/mixed.js", "--py", "tests/python/functions.py", "--expr-lang", "py", "fib(10) + double(3) + JS_LIMIT"]);
    assert_eq!((code, out), (0, vec!["68".to_string()]), "{stderr}");
}

/// JavaScript newer than the native engine accepts runs in QuickJS.
#[test]
fn quickjs_runs_modern_javascript() {
    let (code, out, stderr) = eval(&[
        "--js-engine",
        "quickjs",
        "[1, 2].map(x => x * 2).join()",
        "class A { get v() { return 5 } }; new A().v",
        "let q = 3; q * 2",
        "`${1 + 1} items`",
        "new Proxy({}, { get: (t, n) => n.length }).hello",
        "const [a, ...rest] = [1, 2, 3]; rest.length",
        "nope.x",
    ]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(&out[..6], ["2,4", "5", "6", "2 items", "5", "2"]);
    assert!(out[6].starts_with("ERROR: ReferenceError"), "{out:?}");
}

/// A functions file the native engine refuses is loaded by QuickJS without
/// being asked; `--js-engine native` keeps the refusal.
#[test]
fn quickjs_is_chosen_when_the_native_engine_refuses_a_file() {
    let expr = "CSQs('a|1.5,b|2', ['gene', 'af'], ['af']).map(function (c) { return c.af }).join('+')";
    let (code, out, stderr) = eval(&["--js", "js/csq.js", expr]);
    assert_eq!((code, out), (0, vec!["1.5+2".to_string()]), "{stderr}");
    let (code, _, stderr) = eval(&["--js", "js/csq.js", "--js-engine", "native", expr]);
    assert_eq!(code, 1);
    assert!(stderr.contains("unsupported JavaScript"), "{stderr}");
}

/// QuickJS runs JavaScript only.
#[test]
fn quickjs_and_python_do_not_mix() {
    let (code, _, stderr) = eval(&["--js-engine", "quickjs", "--py", "tests/python/functions.py", "1"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("cannot be combined with Python"), "{stderr}");
}

/// `let` and `const` in a command-line expression are new for every
/// variant; before, the second variant failed with "redeclaration".
#[test]
fn quickjs_let_is_scoped_to_one_evaluation() {
    let out = Command::new(env!("CARGO_BIN_EXE_slivar-rs"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["expr", "-v", "tests/data/review/base.vcf", "--info", "let d = INFO.DP; const two = 2; d * two > 100", "-o", "/dev/null"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("using the QuickJS engine"), "{stderr}");
    assert!(!stderr.contains("redeclaration"), "{stderr}");
    assert!(stderr.contains("wrote 2 variants"), "{stderr}");
}

fn expr_run(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_slivar-rs"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("SLIVAR_QUIET", "1")
        .args(["expr", "-v", "tests/data/review/base.vcf", "-p", "tests/data/review/base.ped"])
        .args(args)
        .output()
        .unwrap();
    let records: String = String::from_utf8_lossy(&out.stdout).lines().filter(|l| !l.starts_with('#')).map(|l| format!("{l}\n")).collect();
    (out.status.code().unwrap_or(-1), records, String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Findings of the review of the QuickJS fallback: each of these gave a
/// result different from upstream, without an error.
#[test]
fn quickjs_review_findings_stay_fixed() {
    // Deep recursion is an error, not a crash of the process, and moderate
    // recursion works on every platform. The 16 MiB limit holds about
    // 11,000 calls in an x86-64 Linux debug build and about 1,700 in an
    // arm64 macOS one (see STACK_LIMIT in src/engine/quick.rs).
    let (code, out, _) = eval(&["--js-engine", "quickjs", "(function f(){ f() })()", "function g(n){return n==0?0:1+g(n-1)}; g(1000)"]);
    assert_eq!(code, 0);
    assert!(out[0].starts_with("ERROR: RangeError"), "{out:?}");
    assert_eq!(out[1], "1000");

    // An assignment to a slivar object is seen by the next expression.
    let (code, assigned, _) = expr_run(&["--js-engine", "quickjs", "--trio", "a:kid.DP = 1000; true", "--trio", "b:kid.DP > 500"]);
    assert_eq!(code, 0);
    assert_eq!(assigned.lines().filter(|l| l.contains(";b=kid") || l.contains("\tb=kid")).count(), assigned.lines().count(), "{assigned}");
    // An invented INFO field lasts across variants; an overwritten one does not.
    let (_, kept, _) = expr_run(&["--js-engine", "quickjs", "--info", "'zz' in INFO || (INFO.zz = 1, false)"]);
    assert_eq!(kept.lines().count(), 9, "{kept}");
    let (_, lapsed, _) = expr_run(&["--js-engine", "quickjs", "--info", "INFO.DP == 5 || (INFO.DP = 5, false)"]);
    // Upstream writes the same four: the three records whose DP is 5, and one without DP, where the read fails.
    assert_eq!(lapsed.lines().map(|l| l.split('\t').take(2).collect::<Vec<_>>().join(":")).collect::<Vec<_>>(), ["chr1:400", "chr2:100", "chr2:200", "chr2:300"]);

    // A function declared in one expression is visible to the others.
    let (_, quick, stderr) = expr_run(&["--js-engine", "quickjs", "--info", "function hlp(x){ return x > 20 }; true", "--trio", "t:hlp(kid.DP)"]);
    let (_, native, _) = expr_run(&["--js-engine", "native", "--info", "function hlp(x){ return x > 20 }; true", "--trio", "t:hlp(kid.DP)"]);
    assert!(!stderr.contains("hlp is not defined"), "{stderr}");
    assert_eq!(quick, native);

    // What is not a program is refused when loaded, as upstream does.
    for bad in ["return true", "true }); (function(){ return true", "function(){ return true }", "{a: 1}.a", "new.target"] {
        let (code, records, stderr) = expr_run(&["--js-engine", "quickjs", "--info", bad]);
        assert_eq!((code, records.as_str()), (1, ""), "{bad}: {stderr}");
    }

    // The bridge's own functions are out of reach.
    let (_, out, _) = eval(&["--js-engine", "quickjs", "typeof __slivar_get + typeof __slivar_has + typeof __slivar_proxy"]);
    assert_eq!(out, ["undefinedundefinedundefined"]);

    // Promise jobs run and are freed; arrays print as in the native engine.
    let (_, out, _) = eval(&["--js-engine", "quickjs", "var seen = 0; Promise.resolve(4).then(function (v) { seen = v }); 1", "seen", "[1, 2, [3]]"]);
    assert_eq!(out, ["1", "4", "1,2,3"]);
}

/// Reaching QuickJS's memory limit stops the run. Before, the samples of
/// the previous family stayed in `fam` and the run went on with exit 0.
#[test]
fn quickjs_out_of_memory_stops_the_run() {
    let dir = std::env::temp_dir().join(format!("slivar-rs-oom-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let js = dir.join("hog.js");
    fs::write(&js, "var hog = [];\nfunction fill() {\n  try { while (true) { hog.push(new Array(4096).join('x') + hog.length) } } catch (e) { }\n  try { while (true) { hog.push('y' + hog.length) } } catch (e) { }\n  return true;\n}\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_slivar-rs"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("SLIVAR_QUIET", "1")
        .env("SLIVAR_QUICKJS_MEMORY_MB", "32")
        .args(["expr", "-v", "tests/data/review/base.vcf", "-p", "tests/data/review/base.ped", "--js-engine", "quickjs", "--js", js.to_str().unwrap(), "--family-expr", "f:fill() && fam[0].het"])
        .output()
        .unwrap();
    let (code, stderr) = (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stderr).into_owned());
    let records: String = String::from_utf8_lossy(&out.stdout).lines().filter(|l| !l.starts_with('#')).collect();
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("out of memory"), "{stderr}");
    assert_eq!(records, "");
}

/// `eval` chooses its engine as `expr` does.
#[test]
fn eval_falls_back_and_refuses_python_with_quickjs() {
    let (code, out, stderr) = eval(&["let q = 3; q * 2"]);
    assert_eq!((code, out), (0, vec!["6".to_string()]));
    assert!(stderr.contains("using the QuickJS engine"), "{stderr}");
    let (code, _, stderr) = eval(&["--js-engine", "quickjs", "--expr-lang", "py", "1"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("cannot be combined with Python"), "{stderr}");
}

/// Two bugs of the native engine the same review found.
#[test]
fn native_to_fixed_and_array_comparison_match_upstream() {
    let exprs = ["(1.45).toFixed(1)", "(0.615).toFixed(2)", "(10.235).toFixed(2)", "(2.5).toFixed(0)", "(-2.5).toFixed(0)", "(1.005).toFixed(2)", "'H' > ['G']", "[2] > 1", "[1,2] < 'a'"];
    let want = ["1.4", "0.61", "10.23", "3", "-3", "1.00", "true", "true", "true"];
    for engine in ["native", "quickjs"] {
        let mut args = vec!["--js-engine", engine];
        args.extend(exprs);
        let (_, out, _) = eval(&args);
        assert_eq!(out, want, "{engine}");
    }
}

/// Findings of the review of the fixes above.
#[test]
fn second_quickjs_review_findings_stay_fixed() {
    for engine in ["native", "quickjs"] {
        // toFixed: ties where one unit in the last place shows, large numbers, negative zero.
        let (_, out, _) = eval(&["--js-engine", engine, "(5.818122863769531).toFixed(16)", "(943880328690368.1).toFixed(2)", "(1e21).toFixed(2)", "(-0).toFixed(2)", "(2.5).toFixed(0)", "(-0.001).toFixed(2)", "(999.5).toFixed(0)"]);
        assert_eq!(out, ["5.8181228637695313", "943880328690368.13", "1e+21", "0.00", "3", "-0.00", "1000"], "{engine}");
        // A slivar object cannot be turned into a number or a string, as upstream.
        for expr in ["t:(kid < 1) == false", "t:kid + '' == 'x' || true", "t:[kid, mom].join() || true", "t:isNaN(kid) || true"] {
            let (code, records, stderr) = expr_run(&["--js-engine", engine, "--trio", expr]);
            assert_eq!(code, 0, "{engine} {expr}: {stderr}");
            assert!(stderr.contains("TypeError"), "{engine} {expr}: {stderr}");
            assert!(!records.contains("t=kid"), "{engine} {expr}: {records}");
        }
        // Comparing two objects, or an object with null, converts nothing.
        let (_, records, stderr) = expr_run(&["--js-engine", engine, "--trio", "t:kid != mom && kid != null && kid == kid"]);
        assert!(!stderr.contains("TypeError"), "{engine}: {stderr}");
        assert_eq!(records.lines().filter(|l| l.contains("t=")).count(), 10, "{engine}");
        // A named function expression can call itself.
        let (_, out, _) = eval(&["--js-engine", engine, "(function f(n){ return n < 2 ? 1 : n * f(n - 1) })(5)", "(function f(f){ return f })(3)", "typeof f"]);
        assert_eq!(out, ["120", "3", "undefined"], "{engine}");
        // A program that starts with a block is not an object literal.
        let (_, records, _) = expr_run(&["--js-engine", engine, "--info", "{} -1 < variant.POS - 300"]);
        assert_eq!(records.lines().count(), 6, "{engine}");
    }

    // Assigned properties lapse as upstream's do.
    let (_, _, stderr) = expr_run(&["--js-engine", "quickjs", "--trio", "t:debug('@@' + variant.CHROM + variant.POS + ' ' + kid.id); kid.id = 'ZZ'; true"]);
    let seen: Vec<&str> = stderr.lines().filter(|l| l.starts_with("@@")).collect();
    assert_eq!(seen.len(), 20);
    assert!(seen[2..].iter().all(|l| l.ends_with("ZZ")), "{seen:?}");
    let (_, _, stderr) = expr_run(&["--js-engine", "quickjs", "--info", "if (variant.POS == 200) INFO.FS = 'W'; if (variant.POS != 500) debug('@@' + variant.CHROM + ':' + variant.POS + ' ' + ('FS' in INFO)); true"]);
    assert!(stderr.contains("@@chr1:400 true") && stderr.contains("@@chr1:600 false"), "{stderr}");
    let (_, records, _) = expr_run(&["--js-engine", "quickjs", "--info", "INFO.q = 1; delete INFO.q; delete INFO.nothere; !('q' in INFO)"]);
    assert_eq!(records.lines().count(), 10);

    // A result that refers to one array many times over is not copied without bound.
    let (code, out, _) = eval(&["--js-engine", "quickjs", "var a = [1]; for (var i = 0; i < 9; i++) { a = [a, a, a, a, a, a, a, a, a, a] }; a", "1"]);
    assert_eq!((code, out.len(), out[1].as_str()), (0, 2, "1"));
}

/// QuickJS failing to allocate even the error message is still "out of
/// memory" and stops the run; an error that merely mentions the words is not.
#[test]
fn quickjs_out_of_memory_is_recognised() {
    let run = |limit: &str, expr: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_slivar-rs"))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("SLIVAR_QUIET", "1")
            .env("SLIVAR_QUICKJS_MEMORY_MB", limit)
            .args(["expr", "-v", "tests/data/review/base.vcf", "--js-engine", "quickjs", "--info", expr, "-o", "/dev/null"])
            .output()
            .unwrap();
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    for n in [1000, 1071, 1078, 4096] {
        let (code, stderr) = run("16", &format!("var a = []; if (variant.POS == 300 && variant.CHROM == 'chr1') while (true) {{ a.push(new Array({n}).join('x')) }}"));
        assert_eq!(code, 1, "{n}: {stderr}");
        assert!(stderr.contains("ran out of memory"), "{n}: {stderr}");
    }
    let (code, stderr) = run("16", "INFO['out of memory'] > 1");
    assert_eq!(code, 0, "{stderr}");
    let (code, stderr) = run("lots", "true");
    assert_eq!(code, 1);
    assert!(stderr.contains("SLIVAR_QUICKJS_MEMORY_MB"), "{stderr}");
}

/// Findings of the third review.
#[test]
fn third_quickjs_review_findings_stay_fixed() {
    // A program is wrapped as an expression only when it is one expression statement.
    for (expr, want) in [
        ("function f(){ return true } (variant.POS > 300)", 4),
        ("function f(){ return 5 } -variant.POS < -300", 4),
        ("/* c */ {} -1 < variant.POS - 300", 6),
        ("variant.POS > 300 // c", 4),
    ] {
        for engine in ["native", "quickjs"] {
            let (_, records, stderr) = expr_run(&["--js-engine", engine, "--info", expr]);
            assert_eq!(records.lines().count(), want, "{engine} {expr}: {stderr}");
        }
    }
    for engine in ["native", "quickjs"] {
        // debug() of a slivar object prints the error and the expression goes on.
        let (_, records, stderr) = expr_run(&["--js-engine", engine, "--trio", "t:debug(kid); true"]);
        assert!(stderr.contains("\nTypeError: cannot string coerce Symbol"), "{engine}: {stderr}");
        assert_eq!(records.lines().filter(|l| l.contains("t=kid")).count(), 10, "{engine}");
        // Converting a slivar object is an error in these places too.
        for expr in ["t:var x = kid; x++; true", "t:[kid, mom].sort(); true", "t:var o = {}; o[kid] = 1; true", "t:/a/.test(kid) || true", "t:parseInt('1', kid) || true", "t:debug('a', kid); true"] {
            let (_, records, stderr) = expr_run(&["--js-engine", engine, "--trio", expr]);
            assert!(stderr.contains("TypeError"), "{engine} {expr}: {stderr}");
            assert!(!records.contains("t=kid"), "{engine} {expr}");
        }
        // And not in these.
        let (_, records, stderr) = expr_run(&["--js-engine", engine, "--trio", "t:[kid].sort().length == 1 && kid != function(){} && [kid, mom].indexOf(mom) == 1"]);
        assert_eq!(records.lines().filter(|l| l.contains("t=kid")).count(), 10, "{engine}: {stderr}");
    }
    // The native engine takes 0 to 20 digits, as upstream; no panic above that.
    let (code, out, _) = eval(&["--js-engine", "native", "(1.5).toFixed(1e9)", "(1.5).toFixed(21)", "(1.5).toFixed(-1)", "(1.5).toFixed(20)", "(1.5).toFixed()"]);
    assert_eq!(code, 0);
    assert!(out[..3].iter().all(|l| l.starts_with("ERROR: RangeError")), "{out:?}");
    assert_eq!(&out[3..], ["1.50000000000000000000", "2"]);

    // A functions file that changes built-ins does not change slivar's objects.
    let dir = std::env::temp_dir().join(format!("slivar-rs-pollute-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let js = dir.join("p.js");
    fs::write(&js, "Proxy = function (t, h) { return t };\nObject.prototype[0] = 'zero';\nFunction.prototype.call = function () { return false };\nObject.prototype.foo = 1;\n").unwrap();
    let args = ["--js-engine", "quickjs", "--trio", "t:kid.foo = 2; kid.het && kid.id.length == 3"];
    let (_, plain, _) = expr_run(&args);
    let mut polluted_args = vec!["--js", js.to_str().unwrap()];
    polluted_args.extend(args);
    let (_, polluted, stderr) = expr_run(&polluted_args);
    let _ = fs::remove_dir_all(&dir);
    assert!(plain.contains("t=kid"));
    assert_eq!(plain, polluted, "{stderr}");
}

/// Reaching the memory limit ends the run whatever the script does with the
/// error: caught, hidden by `finally`, freed while unwinding, or raised in a
/// promise callback. One of these crashed the process before.
#[test]
fn quickjs_out_of_memory_cannot_be_swallowed() {
    let run = |expr: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_slivar-rs"))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("SLIVAR_QUIET", "1")
            .env("SLIVAR_QUICKJS_MEMORY_MB", "16")
            .args(["expr", "-v", "tests/data/review/base.vcf", "--js-engine", "quickjs", "--info", expr, "-o", "/dev/null"])
            .output()
            .unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    for expr in [
        "if (variant.POS == 300) { var a = []; try { while (true) { a.push(new Array(3000).join('x')) } } catch (e) { } } true",
        "var b = []; try { while (true) { b.push(new Array(500).join('x')) } } finally { b = null }",
        "(function () { var c = []; while (true) { c.push(new Array(610).join('x')) } })()",
        "Promise.resolve().then(function () { var d = []; while (true) { d.push(new Array(999).join('x')) } }); true",
        "'x'.repeat(1e9).length > 0",
    ] {
        let (code, stderr) = run(expr);
        assert_eq!(code, Some(1), "{expr}: {stderr}");
        assert!(stderr.contains("ran out of memory"), "{expr}: {stderr}");
    }
    // An error that only looks like one is an ordinary error.
    for expr in ["throw new InternalError('out of memory')", "throw null", "INFO['out of memory'] > 1"] {
        let (code, stderr) = run(expr);
        assert_eq!(code, Some(0), "{expr}: {stderr}");
    }
}

/// Findings of the fourth review.
#[test]
fn fourth_quickjs_review_findings_stay_fixed() {
    // Reaching the memory limit while compiling an expression stops `eval`.
    let dir = std::env::temp_dir().join(format!("slivar-rs-compile-oom-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("e.txt");
    let huge = format!("[{}0].length", "[1,2,3,{a:\"x\"}],".repeat(400_000));
    fs::write(&file, format!("1+1\n{huge}\n2+2\n")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_slivar-rs"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("SLIVAR_QUICKJS_MEMORY_MB", "16")
        .args(["eval", "--js-engine", "quickjs", "-f", file.to_str().unwrap()])
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("ran out of memory"));
    assert!(!stdout.contains('4'), "{stdout}");

    // debug() with no argument prints an empty line, as upstream and the native engine.
    for engine in ["native", "quickjs"] {
        let (_, _, stderr) = expr_run(&["--js-engine", engine, "--info", "debug(); debug('@@x'); true"]);
        assert!(stderr.contains("\n\n@@x") || stderr.starts_with("\n@@x"), "{engine}: {stderr:?}");
    }
}
