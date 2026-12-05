//! The expression engine: front ends lower source code to a shared IR that an
//! interpreter evaluates against host objects (variant, INFO, samples).

pub mod interp;
pub mod ir;
pub mod js;
pub mod py;
pub mod pyrt;
pub mod quick;
pub mod value;

/// The language of an expression or functions file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Lang {
    Js,
    Py,
}

/// Which engine runs JavaScript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum JsEngine {
    /// The native engine, falling back to QuickJS for code it refuses.
    Auto,
    Native,
    Quickjs,
}

/// Why the native engine cannot run this JavaScript, if it cannot: the first
/// "not supported" refusal among the expressions and the functions file.
/// Other errors are left for the real run to report.
pub fn native_refusal(expressions: &[&str], functions: Option<&str>) -> Option<String> {
    struct Nothing;
    impl interp::Host for Nothing {
        fn get(&mut self, _: value::HostObj, _: &str) -> value::JsResult<value::Value> {
            Ok(value::Value::Undefined)
        }
        fn has(&mut self, _: value::HostObj, _: &str) -> bool {
            false
        }
        fn debug(&mut self, _: &str) {}
    }
    let refusal = |message: &str| (message.contains("not supported by slivar-rs") || message.contains("unsupported JavaScript")).then(|| message.lines().next().unwrap_or("").to_string());
    let mut engine = interp::Engine::new();
    for source in expressions {
        if let Err(e) = engine.compile_js(source) {
            if let Some(r) = refusal(&e) {
                return Some(r);
            }
        }
    }
    if let Some(source) = functions {
        match engine.compile_js_file(source) {
            Err(e) => return refusal(&e),
            // Loading runs the file's top-level code, which may itself use
            // something the native engine lacks.
            Ok(program) => {
                if let Err(e) = engine.run(&program, &mut Nothing) {
                    return refusal(&e.msg);
                }
            }
        }
    }
    None
}
