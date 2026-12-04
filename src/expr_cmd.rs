//! The `expr` subcommand. Milestone M1: argument surface, pedigree matching,
//! and VCF/BCF pass-through. Expression evaluation arrives in M2.

use crate::ped;
use anyhow::{bail, Context, Result};
use clap::Args;
use rust_htslib::bcf::{self, Read};

#[derive(Args, Debug)]
pub struct ExprArgs {
    /// path to VCF/BCF
    #[arg(short = 'v', long)]
    pub vcf: String,
    /// optional region to limit evaluation. e.g. chr1 or 1:222-333 (or a BED file of regions)
    #[arg(long)]
    pub region: Option<String>,
    /// BED file of exclude regions
    #[arg(short = 'x', long)]
    pub exclude: Option<String>,
    /// path to javascript or python functions to expose to expressions
    #[arg(short = 'j', long)]
    pub js: Option<String>,
    /// pedigree file with family relations, sex, and affected status
    #[arg(short = 'p', long)]
    pub ped: Option<String>,
    /// path to file of group aliases
    #[arg(short = 'a', long)]
    pub alias: Option<String>,
    /// path to output VCF/BCF
    #[arg(short = 'o', long = "out-vcf", default_value = "/dev/stdout")]
    pub out_vcf: String,
    /// only output variants that pass at least one of the filters
    #[arg(long)]
    pub pass_only: bool,
    /// don't evaluate expressions unless at least 1 sample is variable at the variant
    #[arg(long)]
    pub skip_non_variable: bool,
    /// expression(s) applied to each trio where 'mom', 'dad', 'kid' labels are available
    #[arg(long)]
    pub trio: Vec<String>,
    /// expression(s) applied to each family where 'fam' is available
    #[arg(long)]
    pub family_expr: Vec<String>,
    /// expression(s) applied to the groups defined in the alias option
    #[arg(long)]
    pub group_expr: Vec<String>,
    /// expression(s) applied to each sample in the VCF
    #[arg(long)]
    pub sample_expr: Vec<String>,
    /// expression using only attributes from the INFO field or variant
    #[arg(long)]
    pub info: Option<String>,
    /// path(s) to compressed gnotate file(s)
    #[arg(short = 'g', long)]
    pub gnotate: Vec<String>,
}

impl ExprArgs {
    /// Options that are accepted on the command line but not implemented yet.
    /// Failing loudly here is deliberate: silently ignoring a filter would
    /// write unfiltered variants that look like a valid result.
    fn unimplemented_options(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.region.is_some() {
            v.push("--region");
        }
        if self.exclude.is_some() {
            v.push("--exclude");
        }
        if self.js.is_some() {
            v.push("--js");
        }
        if self.alias.is_some() {
            v.push("--alias");
        }
        if !self.trio.is_empty() {
            v.push("--trio");
        }
        if !self.family_expr.is_empty() {
            v.push("--family-expr");
        }
        if !self.group_expr.is_empty() {
            v.push("--group-expr");
        }
        if !self.sample_expr.is_empty() {
            v.push("--sample-expr");
        }
        if self.info.is_some() {
            v.push("--info");
        }
        if !self.gnotate.is_empty() {
            v.push("--gnotate");
        }
        if self.skip_non_variable {
            v.push("--skip-non-variable");
        }
        v
    }
}

fn quiet() -> bool {
    std::env::var("SLIVAR_QUIET").map(|v| !v.is_empty()).unwrap_or(false)
}

/// Output format follows the file extension, as htslib does for upstream slivar.
fn output_format(path: &str) -> (bool, bcf::Format) {
    if path.ends_with(".bcf") {
        (false, bcf::Format::Bcf)
    } else if path.ends_with(".gz") || path.ends_with(".bgz") {
        (false, bcf::Format::Vcf)
    } else {
        (true, bcf::Format::Vcf)
    }
}

pub fn run(args: &ExprArgs) -> Result<()> {
    let todo = args.unimplemented_options();
    if !todo.is_empty() {
        bail!("not implemented yet in slivar-rs: {}", todo.join(", "));
    }

    let mut reader =
        bcf::Reader::from_path(&args.vcf).with_context(|| format!("couldn't open:{}", args.vcf))?;
    reader.set_threads(2)?;

    let vcf_samples: Vec<String> = reader
        .header()
        .samples()
        .iter()
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();

    let samples = match &args.ped {
        Some(path) => ped::match_to_vcf(ped::parse_ped(path)?, &vcf_samples),
        None => ped::from_vcf_samples(&vcf_samples),
    };
    if !quiet() {
        eprintln!(
            "[slivar] {} samples matched in VCF and PED to be evaluated",
            samples.len()
        );
    }

    let header = bcf::Header::from_template(reader.header());
    let (uncompressed, format) = output_format(&args.out_vcf);
    let mut writer = bcf::Writer::from_path(&args.out_vcf, &header, uncompressed, format)
        .with_context(|| format!("couldn't open:{}", args.out_vcf))?;
    writer.set_threads(2)?;

    let mut evaluated: u64 = 0;
    let mut written: u64 = 0;
    for rec in reader.records() {
        let mut rec = rec.context("error reading variant")?;
        evaluated += 1;
        writer.translate(&mut rec);
        writer.write(&rec).context("error writing variant")?;
        written += 1;
    }
    if !quiet() {
        eprintln!(
            "[slivar] Finished. evaluated {evaluated} total variants and wrote {written} variants that passed your slivar expressions."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_follows_extension() {
        assert!(matches!(output_format("x.bcf"), (false, bcf::Format::Bcf)));
        assert!(matches!(output_format("x.vcf.gz"), (false, bcf::Format::Vcf)));
        assert!(matches!(output_format("/dev/stdout"), (true, bcf::Format::Vcf)));
    }
}
