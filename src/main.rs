//! slivar-rs: a Rust port of slivar (https://github.com/brentp/slivar, MIT).

mod comphet;
mod ddc;
mod duodel;
mod engine;
mod eval_cmd;
mod evaluator;
mod expr_cmd;
mod gnotate;
mod groups;
mod impact;
mod make_gnotate;
mod nimtable;
mod numfmt;
mod ped;
mod tsv;
mod vcfio;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "slivar-rs", version, about = "expressions on variants, in Rust")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

// Parsed once per run; boxing the larger variant would buy nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Command {
    /// filter and/or annotate with INFO, trio, sample, group expressions
    #[command(arg_required_else_help = true)]
    Expr(expr_cmd::ExprArgs),
    /// make a gnotate zip file for a given VCF
    #[command(arg_required_else_help = true)]
    MakeGnotate(make_gnotate::MakeGnotateArgs),
    /// find compound hets in a (previously filtered and gene-annotated) VCF
    CompoundHets(comphet::CompHetArgs),
    /// convert a filtered VCF to a tab-separated-value spreadsheet for final examination
    Tsv(tsv::TsvArgs),
    /// find large denovo deletions in parent-child duos using non-transmission from SNP VCF
    DuoDel(duodel::DuoDelArgs),
    /// data-driven cutoffs using mendelian violations and transmissions
    #[command(arg_required_else_help = true)]
    Ddc(ddc::DdcArgs),
    /// evaluate expressions without a VCF, to try out a functions file
    Eval(eval_cmd::EvalArgs),
}

/// Stack for the thread that evaluates expressions. User functions may
/// recurse (pedigree walks), and the engine caps nesting well inside this.
pub const EVAL_STACK_BYTES: usize = 256 * 1024 * 1024;

fn main() {
    // A message that cannot be printed because the reader went away is not a
    // crash: end quietly, with success for stdout and failure for stderr.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let text = info.payload().downcast_ref::<String>().map(String::as_str).or_else(|| info.payload().downcast_ref::<&str>().copied()).unwrap_or("");
        if text.starts_with("failed printing to stdout") {
            std::process::exit(0);
        }
        if text.starts_with("failed printing to stderr") {
            std::process::exit(1);
        }
        default_hook(info);
    }));
    // The program without a subcommand lists them and exits 1, as upstream.
    let bare = std::env::args_os().count() <= 1;
    // Usage errors exit with 1, as upstream does (clap's own choice is 2).
    let cli = Cli::try_parse().unwrap_or_else(|e| {
        let _ = e.print();
        // `expr`, `make-gnotate` and `ddc` without arguments print their help
        // and succeed, as upstream does.
        let help_for_no_arguments = e.kind() == clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand;
        std::process::exit(i32::from(bare || (e.use_stderr() && !help_for_no_arguments)))
    });
    let worker = std::thread::Builder::new()
        .stack_size(EVAL_STACK_BYTES)
        .spawn(move || match cli.command {
            Command::Expr(args) => expr_cmd::run(&args),
            Command::MakeGnotate(args) => make_gnotate::run(&args),
            Command::CompoundHets(args) => comphet::run(&args),
            Command::Tsv(args) => tsv::run(&args),
            Command::DuoDel(args) => duodel::run(&args),
            Command::Ddc(args) => ddc::run(&args),
            Command::Eval(args) => eval_cmd::run(&args),
        })
        .expect("failed to start worker thread");
    let result = match worker.join() {
        Ok(r) => r,
        Err(_) => std::process::exit(101),
    };
    if let Err(err) = result {
        // A reader that stops early (`| head`) is not a failure.
        let closed_pipe = err.chain().any(|c| c.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe));
        if closed_pipe {
            std::process::exit(0);
        }
        eprintln!("[slivar-rs] ERROR {err:#}");
        std::process::exit(1);
    }
}
