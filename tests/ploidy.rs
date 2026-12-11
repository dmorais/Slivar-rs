//! Sex-aware genotypes: haploid calls (`1`, `0`, `.`) on X, Y and MT, on
//! their own or next to diploid calls in the same record, without a
//! `bcftools +fixploidy` step. tests/data/ploidy.vcf is a quartet with an
//! affected son; the NOTE field of each record says what it exercises.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Run a subcommand; returns (exit code, stdout, stderr, output file if `-o` was used).
fn run(sub: &str, args: &[&str], out_file: bool) -> (i32, String, String, String) {
    let tmp = std::env::temp_dir().join(format!("slivar-rs-ploidy-{}-{}", std::process::id(), rand_suffix()));
    fs::create_dir_all(&tmp).unwrap();
    let out = tmp.join("out.vcf");
    let mut command = Command::new(env!("CARGO_BIN_EXE_slivar-rs"));
    command.current_dir(repo()).arg(sub).args(args);
    if out_file {
        command.arg("-o").arg(&out);
    }
    let output = command.output().unwrap();
    let written = fs::read_to_string(&out).unwrap_or_default();
    let _ = fs::remove_dir_all(&tmp);
    (output.status.code().unwrap_or(-1), String::from_utf8_lossy(&output.stdout).into_owned(), String::from_utf8_lossy(&output.stderr).into_owned(), written)
}

fn rand_suffix() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64
}

/// INFO of each record keyed by position, as `name -> value` (flags map to "").
fn infos(vcf: &str) -> BTreeMap<u32, BTreeMap<String, String>> {
    vcf.lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| {
            let cols: Vec<&str> = l.split('\t').collect();
            let pos: u32 = cols[1].parse().unwrap();
            let info = cols[7].split(';').map(|kv| match kv.split_once('=') {
                Some((k, v)) => (k.to_string(), v.to_string()),
                None => (kv.to_string(), String::new()),
            });
            (pos, info.collect())
        })
        .collect()
}

const DATA: [&str; 4] = ["-v", "tests/data/ploidy.vcf", "-p", "tests/data/ploidy.ped"];

fn expr(extra: &[&str]) -> BTreeMap<u32, BTreeMap<String, String>> {
    let mut args: Vec<&str> = DATA.to_vec();
    args.extend_from_slice(extra);
    let (code, _, stderr, vcf) = run("expr", &args, true);
    assert_eq!(code, 0, "{stderr}");
    assert!(!stderr.to_lowercase().contains("error"), "{stderr}");
    infos(&vcf)
}

fn samples<'a>(info: &'a BTreeMap<String, String>, name: &str) -> &'a str {
    info.get(name).map(String::as_str).unwrap_or("")
}

#[test]
fn genotype_attributes_of_haploid_calls() {
    let got = expr(&[
        "--sample-expr",
        "hemi:sample.hemi",
        "--sample-expr",
        "haploid:sample.ploidy == 1",
        "--sample-expr",
        "homalt:sample.hom_alt",
        "--sample-expr",
        "het:sample.het",
        "--sample-expr",
        "homref:sample.hom_ref",
        "--sample-expr",
        "unknown:sample.unknown",
        "--sample-expr",
        "one_alt:sample.alts == 1",
        "--sample-expr",
        "two_alt:sample.alts == 2",
        "--sample-expr",
        "gt_one:sample.GT.length == 1",
        "--sample-expr",
        "gt_two:sample.GT.length == 2",
    ]);

    // Autosomal diploid record: nothing is hemizygous, GT has two entries.
    let auto = &got[&1000];
    assert_eq!(samples(auto, "hemi"), "");
    assert_eq!(samples(auto, "haploid"), "");
    assert_eq!(samples(auto, "het"), "mom,son");
    assert_eq!(samples(auto, "homref"), "dad,daughter");
    assert_eq!(samples(auto, "gt_two"), "dad,mom,son,daughter");

    // Mixed ploidy: dad `0`, mom `0/1`, son `1`, daughter `0/1`. Upstream
    // reads both males as unknown here; they are hemizygous calls.
    let xr = &got[&5000];
    assert_eq!(samples(xr, "hemi"), "dad,son");
    assert_eq!(samples(xr, "haploid"), "dad,son");
    assert_eq!(samples(xr, "homalt"), "son");
    assert_eq!(samples(xr, "homref"), "dad");
    assert_eq!(samples(xr, "het"), "mom,daughter");
    assert_eq!(samples(xr, "unknown"), "");
    assert_eq!(samples(xr, "one_alt"), "mom,daughter");
    assert_eq!(samples(xr, "two_alt"), "son", "alts is the genotype class: a hemizygous alternate is 2, as after +fixploidy -f 2");
    assert_eq!(samples(xr, "gt_one"), "dad,son", "GT drops htslib's padding");
    assert_eq!(samples(xr, "gt_two"), "mom,daughter");

    // A missing haploid call (`.`) is unknown, not hemizygous, and still haploid.
    let missing = &got[&5200];
    assert_eq!(samples(missing, "unknown"), "son");
    assert_eq!(samples(missing, "hemi"), "dad");
    assert_eq!(samples(missing, "haploid"), "dad,son");
    assert_eq!(samples(missing, "gt_one"), "dad,son");

    // Every sample haploid (chrY): females are `.`.
    let y = &got[&9100];
    assert_eq!(samples(y, "haploid"), "dad,mom,son,daughter");
    assert_eq!(samples(y, "hemi"), "dad,son");
    assert_eq!(samples(y, "homref"), "dad");
    assert_eq!(samples(y, "homalt"), "son");
    assert_eq!(samples(y, "het"), "", "a haploid alternate is never het");
    assert_eq!(samples(y, "two_alt"), "son");
    // 5500: haploid calls to the second ALT (`2`) are hom-alt too.
    assert_eq!(samples(&got[&5500], "two_alt"), "dad,son");
    assert_eq!(samples(&got[&5500], "hemi"), "dad,son");
    assert_eq!(samples(y, "unknown"), "mom,daughter");
}

#[test]
fn variant_attributes_count_alleles_by_ploidy() {
    let got = expr(&[
        "--family-expr",
        "aaf_half:variant.aaf == 0.5",
        "--family-expr",
        "aaf_one:variant.aaf == 1",
        "--family-expr",
        "hom_alt_two:variant.num_hom_alt == 2",
        "--family-expr",
        "hom_alt_one:variant.num_hom_alt == 1",
        "--family-expr",
        "het_one:variant.num_het == 1",
        "--family-expr",
        "unknown_two:variant.num_unknown == 2",
        "--family-expr",
        "call_rate_3_of_4:variant.call_rate == 0.75",
        "--family-expr",
        "aaf_third:variant.aaf > 0.333 && variant.aaf < 0.334",
        "--family-expr",
        "aaf_bounded:variant.aaf <= 1",
        "--family-expr",
        "aaf_sixth:variant.aaf > 0.166 && variant.aaf < 0.167",
    ]);
    for (pos, info) in &got {
        assert!(info.contains_key("aaf_bounded"), "aaf above 1 at {pos}");
    }
    // 5500: dad `2`, son `2` (one allele each), females 0/0: 2 of 6 alleles.
    assert!(got[&5500].contains_key("aaf_third"));
    // 5100: dad `1`, daughter `0/1`: 2 of 6. 5700: dad `1` alone: 1 of 6.
    assert!(got[&5100].contains_key("aaf_third"));
    assert!(got[&5700].contains_key("aaf_sixth"));
    // dad 0 (1 allele), mom 0/1, son 1, daughter 0/1: 3 alternates over 6 alleles.
    assert!(got[&5000].contains_key("aaf_half"));
    // Sex-blind calls of the same site (0/0, 0/1, 1/1, 0/1): 4 over 8.
    assert!(got[&5400].contains_key("aaf_half"));
    // Hemizygous alternates count with the homozygous alternates.
    assert!(got[&9000].contains_key("hom_alt_two"));
    assert!(got[&9000].contains_key("aaf_one"));
    assert!(got[&9000].contains_key("unknown_two"));
    assert!(got[&5100].contains_key("hom_alt_one"), "hemizygous dad");
    assert!(got[&5100].contains_key("het_one"), "daughter");
    assert!(got[&5200].contains_key("call_rate_3_of_4"));
    // 9100: dad 0, son 1 over 2 called alleles.
    assert!(got[&9100].contains_key("aaf_half"));
}

/// The shipped X-linked functions give the same answer for a sex-aware
/// call set (haploid males) and for the sex-blind call set of the same
/// site, in every engine.
#[test]
fn shipped_functions_handle_hemizygous_calls() {
    let js = [
        "--trio",
        "xr:x_recessive(kid, mom, dad)",
        "--trio",
        "xdn:x_denovo(kid, mom, dad)",
        "--trio",
        "dn:denovo(kid, mom, dad)",
        "--trio",
        "rec:recessive(kid, mom, dad)",
        "--trio",
        "chs:comphet_side(kid, mom, dad)",
        "--trio",
        "upd:uniparent_disomy(kid, mom, dad)",
        "--trio",
        "fad:fake_auto_dom(kid, mom, dad)",
        "--family-expr",
        "seg_rec:fam.every(segregating_recessive)",
        "--family-expr",
        "seg_dom:fam.every(segregating_dominant)",
        "--family-expr",
        "seg_dn:fam.every(segregating_denovo)",
    ];
    let py = [
        "--trio",
        "xr:x_recessive(kid, mom, dad)",
        "--trio",
        "xdn:x_denovo(kid, mom, dad)",
        "--trio",
        "dn:denovo(kid, mom, dad)",
        "--trio",
        "rec:recessive(kid, mom, dad)",
        "--trio",
        "chs:comphet_side(kid, mom, dad)",
        "--trio",
        "upd:uniparent_disomy(kid, mom, dad)",
        "--trio",
        "fad:fake_auto_dom(kid, mom, dad)",
        "--family-expr",
        "seg_rec:all(segregating_recessive(s) for s in fam)",
        "--family-expr",
        "seg_dom:all(segregating_dominant(s) for s in fam)",
        "--family-expr",
        "seg_dn:all(segregating_denovo(s) for s in fam)",
    ];
    let runs: [(&str, Vec<&str>); 3] = [
        ("native", [&["--js", "js/slivar-functions.js", "--js-engine", "native"][..], &js[..]].concat()),
        ("quickjs", [&["--js", "js/slivar-functions.js", "--js-engine", "quickjs"][..], &js[..]].concat()),
        ("python", [&["--py", "py/slivar-functions.py"][..], &py[..]].concat()),
    ];
    for (engine, args) in runs {
        let got = expr(&args);
        let flags = |pos: u32| -> Vec<(&str, &str)> {
            let skip = ["NOTE", "BCSQ", "impactful", "genic", "highest_impact_order"];
            let mut v: Vec<(&str, &str)> = got[&pos].iter().filter(|(k, _)| !skip.contains(&k.as_str())).map(|(k, v)| (k.as_str(), v.as_str())).collect();
            v.sort();
            v
        };
        // The affected son is hemizygous for the alternate, mom is a carrier.
        // comphet_side and fake_auto_dom flag the daughter: het from mom, dad hom-ref.
        let xr = vec![("chs", "daughter"), ("fad", "daughter"), ("seg_rec", "son"), ("xr", "son")];
        assert_eq!(flags(5000), xr, "{engine}: sex-aware calls");
        assert_eq!(flags(5400), xr, "{engine}: sex-blind calls of the same site");
        // Unaffected hemizygous dad, carrier daughter, hom-ref son: the son
        // looks like a uniparental disomy (dad hom-alt, mom hom-ref, kid
        // hom-ref). The daughter's het came from her father's single X, so
        // comphet_side counts him as the transmitting side; on the sex-blind
        // twin he is a diploid 1/1 and upstream's rule rejects him.
        assert_eq!(flags(5100), vec![("chs", "daughter"), ("upd", "son")], "{engine}: hemizygous dad");
        assert_eq!(flags(5600), vec![("upd", "son")], "{engine}: sex-blind twin of 5100");
        let hemi_dad_homref_kids = vec![("upd", "son,daughter")];
        assert_eq!(flags(5700), hemi_dad_homref_kids, "{engine}");
        assert_eq!(flags(5800), hemi_dad_homref_kids, "{engine}: sex-blind twin of 5700");
        // A hemizygous de novo in the affected son: x_denovo, and the
        // dominant and recessive segregation checks, as on the sex-blind twin.
        let denovo_son = vec![("seg_dom", "son"), ("seg_rec", "son"), ("xdn", "son")];
        assert_eq!(flags(6000), denovo_son, "{engine}: hemizygous de novo");
        assert_eq!(flags(6100), denovo_son, "{engine}: sex-blind twin of 6000");
        assert_eq!(flags(5300), vec![], "{engine}: everyone carries the alternate");
        assert_eq!(flags(9000), vec![], "{engine}: chrY, both males alternate");
        assert_eq!(flags(1000), vec![("chs", "son"), ("fad", "son")], "{engine}: autosomal control");
    }
}

/// The subcommands that reason on 0/1/2 see a hemizygous alternate as 2.
#[test]
fn tsv_reports_a_hemizygous_alternate_as_two() {
    let tmp = std::env::temp_dir().join(format!("slivar-rs-ploidy-tsv-{}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();
    let flagged = tmp.join("flagged.vcf");
    let mut args: Vec<&str> = DATA.to_vec();
    args.extend_from_slice(&["--js", "js/slivar-functions.js", "--trio", "xr:x_recessive(kid, mom, dad)", "-o"]);
    let flagged_str = flagged.to_str().unwrap().to_string();
    args.push(&flagged_str);
    let (code, _, stderr, _) = run("expr", &args, false);
    assert_eq!(code, 0, "{stderr}");

    let (code, stdout, stderr, _) = run("tsv", &["-s", "xr", "-p", "tests/data/ploidy.ped", &flagged_str], false);
    assert_eq!(code, 0, "{stderr}");
    let rows: Vec<&str> = stdout.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(rows.len(), 3, "{stdout}"); // chrX:5000, 5400 and 7000
    for row in rows {
        let cols: Vec<&str> = row.split('\t').collect();
        assert_eq!(cols[2], "son");
        assert_eq!(cols[4], "2,0,1", "genotype(sample,dad,mom): {row}");
    }
    let _ = fs::remove_dir_all(&tmp);
}

/// tests/data/review/ploidy.vcf mixes haploid, diploid and triploid calls in
/// every position of the record. Upstream reads a haploid call padded in a
/// wider record as unknown; slivar-rs reads it as the hemizygous call it is.
#[test]
fn review_fixture_with_padding_in_every_position() {
    let data = ["-v", "tests/data/review/ploidy.vcf", "-p", "tests/data/review/base.ped"];
    let mut args = data.to_vec();
    args.extend_from_slice(&[
        "--sample-expr",
        "het:sample.het",
        "--sample-expr",
        "homalt:sample.hom_alt",
        "--sample-expr",
        "hemi:sample.hemi",
        "--sample-expr",
        "unk:sample.unknown",
        "--sample-expr",
        "p:sample.ploidy == sample.GT.length",
        "--trio",
        "dn:kid.het && dad.hom_ref",
        "--trio",
        "x:kid.hom_alt || kid.alts == 1",
        "--family-expr",
        "no_het:variant.num_het == 0",
        "--family-expr",
        "two_hom_alt:variant.num_hom_alt == 2",
        "--family-expr",
        "cr1:variant.call_rate == 1",
        "--family-expr",
        "aaf_two_thirds:variant.aaf > 0.66 && variant.aaf < 0.67",
    ]);
    let (code, _, stderr, vcf) = run("expr", &args, true);
    assert_eq!(code, 0, "{stderr}");
    let got = infos(&vcf);
    for info in got.values() {
        assert_eq!(samples(info, "p"), "kid,dad,mom,sib", "ploidy is the length of GT");
    }
    // 100: kid 0/1, dad 1, mom 0/1, sib 1/1
    assert_eq!(samples(&got[&100], "het"), "kid,mom");
    assert_eq!(samples(&got[&100], "homalt"), "dad,sib");
    assert_eq!(samples(&got[&100], "hemi"), "dad");
    assert_eq!(samples(&got[&100], "unk"), "");
    // 200: kid 1 (hemizygous, so not het), dad 0/0
    assert!(!got[&200].contains_key("dn"));
    assert_eq!(samples(&got[&200], "x"), "kid,sib"); // sib is 1/1
    assert_eq!(samples(&got[&200], "hemi"), "kid");
    // 300: sib 1 in the last column
    assert_eq!(samples(&got[&300], "homalt"), "sib");
    assert_eq!(samples(&got[&300], "hemi"), "sib");
    // 400: kid `.`
    assert_eq!(samples(&got[&400], "unk"), "kid");
    assert_eq!(samples(&got[&400], "hemi"), "");
    assert!(!got[&400].contains_key("cr1"));
    // 500: every call haploid (kid 1, dad 0, mom 1, sib .): no het, 2 hom-alt, aaf 2/3
    assert_eq!(samples(&got[&500], "hemi"), "kid,dad,mom");
    assert_eq!(samples(&got[&500], "homalt"), "kid,mom");
    assert_eq!(samples(&got[&500], "het"), "");
    assert!(got[&500].contains_key("no_het"));
    assert!(got[&500].contains_key("two_hom_alt"));
    assert!(got[&500].contains_key("aaf_two_thirds"));
    // 600: kid 0/1/1 sums to 2 alternates, as upstream reads it
    assert_eq!(samples(&got[&600], "homalt"), "kid,sib");
    assert_eq!(samples(&got[&600], "hemi"), "");
    assert!(got[&600].contains_key("cr1"));
}

/// A hemizygous kid is never a compound heterozygote: the son's two X
/// variants in GH (one from mom, one from dad) sit on his single X, and
/// would be paired if a hemizygous alternate were read as het. His
/// autosomal pair in GA is found. The daughter is paired in GX: 5100 (from
/// her hemizygous father, who transmits his single X) with 5000 and with
/// 5400 (from her mother). 5600, where the father is a diploid 1/1, keeps
/// upstream's rejection, and 5000 with 5400 both come from the mother.
#[test]
fn compound_hets_skip_hemizygous_kids() {
    let tmp = std::env::temp_dir().join(format!("slivar-rs-ploidy-ch-{}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();
    let out = tmp.join("ch.vcf");
    let out_str = out.to_str().unwrap().to_string();
    let (code, _, stderr, _) = run("compound-hets", &["-v", "tests/data/ploidy.vcf", "-p", "tests/data/ploidy.ped", "-o", &out_str], false);
    assert_eq!(code, 0, "{stderr}");
    let vcf = fs::read_to_string(&out).unwrap();
    let got = infos(&vcf);
    let pairs: Vec<(u32, String)> = got.iter().filter_map(|(pos, info)| info.get("slivar_comphet").map(|v| (*pos, v.clone()))).collect();
    let positions: Vec<u32> = pairs.iter().map(|(p, _)| *p).collect();
    assert_eq!(positions, vec![1000, 1100, 5000, 5100, 5400], "{vcf}");
    for (pos, v) in &pairs {
        let who = if *pos < 5000 { "son/GA/" } else { "daughter/GX/" };
        assert!(v.split(',').all(|p| p.starts_with(who)), "{pos}: {v}");
    }
    assert!(pairs.iter().find(|(p, _)| *p == 5100).unwrap().1.split(',').count() == 2, "5100 pairs with 5000 and 5400");
    let _ = fs::remove_dir_all(&tmp);
}

/// A female with a called haploid genotype on X gets one warning per run;
/// a haploid call on Y (first record: mom `1`, daughter `0`) gets none.
#[test]
fn female_haploid_x_call_warns_once() {
    let tmp = std::env::temp_dir().join(format!("slivar-rs-ploidy-warn-{}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();
    let vcf = tmp.join("w.vcf");
    let header = fs::read_to_string(repo().join("tests/data/ploidy.vcf")).unwrap();
    let header: String = header.lines().filter(|l| l.starts_with('#')).map(|l| format!("{l}\n")).collect();
    fs::write(
        &vcf,
        format!(
            "{header}chrY\t50\t.\tA\tG\t50\tPASS\t.\tGT\t1\t1\t1\t0\nchrX\t100\t.\tA\tG\t50\tPASS\t.\tGT\t0\t1\t1\t0/1\nchrX\t200\t.\tA\tG\t50\tPASS\t.\tGT\t0\t0\t1\t0/0\nchrY\t300\t.\tA\tG\t50\tPASS\t.\tGT\t1\t.\t1\t.\n"
        ),
    )
    .unwrap();
    let vcf_str = vcf.to_str().unwrap().to_string();
    let (code, _, stderr, _) = run("expr", &["-v", &vcf_str, "-p", "tests/data/ploidy.ped", "--sample-expr", "h:sample.hemi"], true);
    assert_eq!(code, 0, "{stderr}");
    let warnings: Vec<&str> = stderr.lines().filter(|l| l.contains("female in the pedigree but has a haploid call")).collect();
    assert_eq!(warnings.len(), 1, "{stderr}");
    assert!(warnings[0].contains("mom") && warnings[0].contains("chrX:100"), "{}", warnings[0]);
    let _ = fs::remove_dir_all(&tmp);
}

/// At a multiallelic site a father's haploid `2` is a call to another ALT
/// than the daughter's `0/1`: it is not a transmitting side, in
/// `compound-hets` and in `comphet_side`; a father's haploid `1` at such a
/// site is (gene GI).
#[test]
fn hemizygous_father_transmits_the_first_alt_only() {
    let tmp = std::env::temp_dir().join(format!("slivar-rs-ploidy-multi-{}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();
    let vcf = tmp.join("m.vcf");
    let header = fs::read_to_string(repo().join("tests/data/ploidy.vcf")).unwrap();
    let header: String = header.lines().filter(|l| l.starts_with('#')).map(|l| format!("{l}\n")).collect();
    // GX: 5000 dad `2` (ALT T; AD[1] = 10 lets him pass hq1's depth check,
    // AD[0] + AD[1] >= 6, so only the allele check can reject him), daughter
    // 0/1 (ALT G); 5100 dad `0`, mom 0/1, daughter 0/1.
    // GH: the same at a biallelic site with dad `1` at 7000: a pair.
    // GI: dad `1` at a multiallelic site (8000): still the first ALT, a pair.
    fs::write(
        &vcf,
        format!(
            "{header}chrX\t5000\t.\tA\tG,T\t50\tPASS\tBCSQ=missense|GX\tGT:AD:DP:GQ\t2:0,10,30:40:99\t0/0:30,0,0:30:99\t0:30,0,0:30:99\t0/1:15,15,0:30:99\n\
             chrX\t5100\t.\tA\tG\t50\tPASS\tBCSQ=missense|GX\tGT:AD:DP:GQ\t0:30,0:30:99\t0/1:15,15:30:99\t0:30,0:30:99\t0/1:15,15:30:99\n\
             chrX\t7000\t.\tA\tG\t50\tPASS\tBCSQ=missense|GH\tGT:AD:DP:GQ\t1:0,30:30:99\t0/0:30,0:30:99\t0:30,0:30:99\t0/1:15,15:30:99\n\
             chrX\t7100\t.\tA\tG\t50\tPASS\tBCSQ=missense|GH\tGT:AD:DP:GQ\t0:30,0:30:99\t0/1:15,15:30:99\t0:30,0:30:99\t0/1:15,15:30:99\n\
             chrX\t8000\t.\tA\tG,T\t50\tPASS\tBCSQ=missense|GI\tGT:AD:DP:GQ\t1:0,30,0:30:99\t0/0:30,0,0:30:99\t0:30,0,0:30:99\t0/1:15,15,0:30:99\n\
             chrX\t8100\t.\tA\tG\t50\tPASS\tBCSQ=missense|GI\tGT:AD:DP:GQ\t0:30,0:30:99\t0/1:15,15:30:99\t0:30,0:30:99\t0/1:15,15:30:99\n"
        ),
    )
    .unwrap();
    let vcf_str = vcf.to_str().unwrap().to_string();
    let out = tmp.join("ch.vcf");
    let out_str = out.to_str().unwrap().to_string();
    let (code, _, stderr, _) = run("compound-hets", &["-v", &vcf_str, "-p", "tests/data/ploidy.ped", "-o", &out_str], false);
    assert_eq!(code, 0, "{stderr}");
    let got = infos(&fs::read_to_string(&out).unwrap());
    let paired: Vec<u32> = got.iter().filter(|(_, i)| i.contains_key("slivar_comphet")).map(|(p, _)| *p).collect();
    assert_eq!(paired, vec![7000, 7100, 8000, 8100]);

    let (code, _, stderr, flagged) = run("expr", &["-v", &vcf_str, "-p", "tests/data/ploidy.ped", "--js", "js/slivar-functions.js", "--trio", "chs:comphet_side(kid, mom, dad)"], true);
    assert_eq!(code, 0, "{stderr}");
    let chs: Vec<u32> = infos(&flagged).iter().filter(|(_, i)| i.contains_key("chs")).map(|(p, _)| *p).collect();
    assert_eq!(chs, vec![5100, 7000, 7100, 8000, 8100], "comphet_side: 5000 is not a side, 5100 (from mom) is");
    let _ = fs::remove_dir_all(&tmp);
}
