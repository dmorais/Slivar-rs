//! `eval`: evaluate expressions without a VCF, to try out a functions file.

use crate::engine::interp::Engine;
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
    /// engine for JavaScript (auto: QuickJS when the native engine refuses the functions file or an expression)
    #[arg(long = "js-engine", value_enum, default_value = "auto")]
    pub js_engine: crate::engine::JsEngine,
    /// read expressions from this file, one per line, instead of the command line
    #[arg(short = 'f', long)]
    pub file: Option<String>,
    /// expressions to evaluate; one result is printed per expression
    #[arg(allow_hyphen_values = true)]
    pub expressions: Vec<String>,
}

pub fn run(args: &EvalArgs) -> Result<()> {
    let js_code = match &args.js {
        Some(path) => Some(std::fs::read_to_string(path).with_context(|| format!("couldn't open functions file: {path}"))?),
        None => None,
    };
    let lang = args.expr_lang.unwrap_or(if args.py.is_some() && args.js.is_none() { Lang::Py } else { Lang::Js });
    let mut expressions = args.expressions.clone();
    if let Some(path) = &args.file {
        let text = std::fs::read_to_string(path).with_context(|| format!("couldn't open expressions file: {path}"))?;
        expressions.extend(text.lines().filter(|l| !l.trim().is_empty() && !l.starts_with('#')).map(String::from));
    }
    let python = args.py.is_some() || lang == Lang::Py;
    let quickjs = match args.js_engine {
        crate::engine::JsEngine::Native => false,
        crate::engine::JsEngine::Quickjs => true,
        // Only JavaScript can fall back; a run that uses Python stays native.
        crate::engine::JsEngine::Auto if python => false,
        crate::engine::JsEngine::Auto => {
            let sources: Vec<&str> = expressions.iter().map(String::as_str).collect();
            match crate::engine::native_refusal(&sources, js_code.as_deref()) {
                Some(reason) => {
                    eprintln!("[slivar-rs] using the QuickJS engine, which is slower: the native engine refused this JavaScript ({reason})");
                    true
                }
                None => false,
            }
        }
    };
    if quickjs && python {
        anyhow::bail!("--js-engine quickjs cannot be combined with Python (--py, --expr-lang py)");
    }
    let mut engine = if quickjs { Engine::with_quickjs().map_err(anyhow::Error::msg)? } else { Engine::new() };
    let mut host = NoHost;
    if let (Some(path), Some(code)) = (&args.js, js_code) {
        let program = engine.compile_js_file(&code).map_err(|e| anyhow::anyhow!("in {path}: {e}"))?;
        engine.run(&program, &mut host).map_err(|e| anyhow::anyhow!("in {path}: {e}"))?;
    }
    if let Some(path) = &args.py {
        let code = std::fs::read_to_string(path).with_context(|| format!("couldn't open functions file: {path}"))?;
        let program = engine.compile_py_file(&code).map_err(|e| anyhow::anyhow!("in {path}: {e}"))?;
        engine.run(&program, &mut host).map_err(|e| anyhow::anyhow!("in {path}: {e}"))?;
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
            Err(e) if e.starts_with(crate::engine::quick::OOM_PREFIX) => anyhow::bail!("{e}"),
            Err(e) => format!("ERROR: {}", e.lines().next().unwrap_or("")),
            Ok(program) => match engine.run(&program, &mut host) {
                Ok(value) => match lang {
                    Lang::Py => pyrt::repr_checked(&value).unwrap_or_else(|e| format!("ERROR: {e}")),
                    Lang::Js => value.to_js_string(),
                },
                Err(e) if e.unsupported && e.msg.starts_with(crate::engine::quick::OOM_PREFIX) => anyhow::bail!("{e}"),
                Err(e) => format!("ERROR: {e}"),
            },
        };
        writeln!(out, "{line}")?;
    }
    out.flush()?;
    Ok(())
}
