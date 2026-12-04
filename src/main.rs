//! slivar-rs: a Rust port of slivar (https://github.com/brentp/slivar, MIT).

mod expr_cmd;
mod ped;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "slivar-rs", version, about = "expressions on variants, in Rust")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// filter and/or annotate with INFO, trio, sample, group expressions
    Expr(expr_cmd::ExprArgs),
}

fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Expr(args) => expr_cmd::run(&args),
    };
    if let Err(err) = result {
        eprintln!("[slivar-rs] ERROR {err:#}");
        std::process::exit(1);
    }
}
