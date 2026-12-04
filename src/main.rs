//! slivar-rs: a Rust port of slivar (https://github.com/brentp/slivar, MIT).

mod engine;
mod evaluator;
mod expr_cmd;
mod gnotate;
mod groups;
mod impact;
mod make_gnotate;
mod ped;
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
    Expr(expr_cmd::ExprArgs),
    /// make a gnotate zip file for a given VCF
    MakeGnotate(make_gnotate::MakeGnotateArgs),
}

/// Stack for the thread that evaluates expressions. User functions may
/// recurse (pedigree walks), and the engine caps nesting well inside this.
pub const EVAL_STACK_BYTES: usize = 256 * 1024 * 1024;

fn main() {
    let cli = Cli::parse();
    let worker = std::thread::Builder::new()
        .stack_size(EVAL_STACK_BYTES)
        .spawn(move || match cli.command {
            Command::Expr(args) => expr_cmd::run(&args),
            Command::MakeGnotate(args) => make_gnotate::run(&args),
        })
        .expect("failed to start worker thread");
    let result = match worker.join() {
        Ok(r) => r,
        Err(_) => std::process::exit(101),
    };
    if let Err(err) = result {
        eprintln!("[slivar-rs] ERROR {err:#}");
        std::process::exit(1);
    }
}
