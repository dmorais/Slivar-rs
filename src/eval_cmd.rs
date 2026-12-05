//! `eval`: evaluate expressions without a VCF, to try out a functions file.

use crate::engine::interp::Engine;
use crate::engine::value::Value;
use crate::engine::{pyrt, Lang};
use crate::evaluator::NoHost;
use anyhow::{Context, Result};
use clap::Args;

#[derive(Args, Debug)]
pub struct EvalArgs {
    /// path to Python functions (a subset of Python, run natively)
    #[arg(long)]
    pub py: Option<String>,
    /// path to javascript functions
    #[arg(short = 'j', long)]
    pub js: Option<String>,
    /// language of the expressions [default: py with --py alone, otherwise js]
    #[arg(long = "expr-lang", value_enum)]
    pub expr_lang: Option<Lang>,
    /// read expressions from this file, one per line, instead of the command line
    #[arg(short = 'f', long)]
    pub file: Option<String>,
    /// expressions to evaluate; one result is printed per expression
    #[arg(allow_hyphen_values = true)]
    pub expressions: Vec<String>,
}

pub fn run(args: &EvalArgs) -> Result<()> {
    let mut engine = Engine::new();
    let mut host = NoHost;
    if let Some(path) = &args.js {
        let code = std::fs::read_to_string(path).with_context(|| format!("couldn't open functions file: {path}"))?;
        let program = engine.compile_js_file(&code).map_err(|e| anyhow::anyhow!("in {path}: {e}"))?;
        engine.run(&program, &mut host).map_err(|e| anyhow::anyhow!("in {path}: {e}"))?;
    }
    if let Some(path) = &args.py {
        let code = std::fs::read_to_string(path).with_context(|| format!("couldn't open functions file: {path}"))?;
        let program = engine.compile_py_file(&code).map_err(|e| anyhow::anyhow!("in {path}: {e}"))?;
        engine.run(&program, &mut host).map_err(|e| anyhow::anyhow!("in {path}: {e}"))?;
    }
    let lang = args.expr_lang.unwrap_or(if args.py.is_some() && args.js.is_none() { Lang::Py } else { Lang::Js });
    let mut expressions = args.expressions.clone();
    if let Some(path) = &args.file {
        let text = std::fs::read_to_string(path).with_context(|| format!("couldn't open expressions file: {path}"))?;
        expressions.extend(text.lines().filter(|l| !l.trim().is_empty() && !l.starts_with('#')).map(String::from));
    }
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    for source in &expressions {
        let compiled = match lang {
            Lang::Js => engine.compile_js(source),
            Lang::Py => engine.compile_py(source),
        };
        let line = match compiled {
            Err(e) => format!("ERROR: {}", e.lines().next().unwrap_or("")),
            Ok(program) => match engine.run(&program, &mut host) {
                Ok(value) => show(&value, lang),
                Err(e) => format!("ERROR: {e}"),
            },
        };
        writeln!(out, "{line}")?;
    }
    out.flush()?;
    Ok(())
}

fn show(value: &Value, lang: Lang) -> String {
    match lang {
        Lang::Py => pyrt::py_repr(value),
        Lang::Js => value.to_js_string(),
    }
}
