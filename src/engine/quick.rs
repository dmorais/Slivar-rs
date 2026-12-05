//! Fallback JavaScript engine: QuickJS, for code the native engine refuses
//! (ES2015+ syntax, `Proxy`, getters, ...). slivar's objects (`INFO`,
//! `variant`, samples) are proxies whose property reads go through the same
//! `Host` as the native engine, so both engines see identical values and
//! raise identical "unknown attribute" errors.

use super::interp::Host;
use super::value::{HostObj, JsError, JsResult, Value};
use rquickjs::{CatchResultExt, CaughtError, Context, Ctx, Function, Persistent, Runtime};
use super::value::ArrayRef;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

thread_local! {
    /// The host of the evaluation in progress on this thread.
    static HOST: Cell<Option<*mut (dyn Host + 'static)>> = const { Cell::new(None) };
    /// JavaScript arrays made for the host's arrays, by the address of the
    /// host array, which is kept alive alongside. The host hands out the
    /// same array for a field until the next variant, so `INFO.AF == INFO.AF`
    /// holds and a change made by one expression is seen by the next, as in
    /// the native engine.
    static ARRAYS: RefCell<HashMap<usize, (ArrayRef, Persistent<rquickjs::Value<'static>>)>> = RefCell::new(HashMap::new());
}

/// The array cache is emptied when it reaches this size.
const MAX_CACHED_ARRAYS: usize = 4096;

/// Makes `host` reachable from the functions QuickJS calls back, for the
/// lifetime of the guard.
struct HostGuard;

impl HostGuard {
    fn new(host: &mut dyn Host) -> Self {
        // SAFETY: the pointer is cleared when the guard drops, which happens
        // before `host`'s borrow ends; it is only dereferenced in between,
        // on this thread, by callbacks running inside the evaluation.
        let ptr: *mut (dyn Host + 'static) = unsafe { std::mem::transmute(host as *mut dyn Host) };
        HOST.with(|h| h.set(Some(ptr)));
        HostGuard
    }
}

impl Drop for HostGuard {
    fn drop(&mut self) {
        HOST.with(|h| h.set(None));
    }
}

fn with_host<T>(f: impl FnOnce(&mut dyn Host) -> T) -> Option<T> {
    let ptr = HOST.with(Cell::get)?;
    // SAFETY: see HostGuard::new.
    Some(f(unsafe { &mut *ptr }))
}

fn object_id(obj: HostObj) -> i32 {
    match obj {
        HostObj::Sample(i) => i as i32,
        HostObj::Info => -1,
        HostObj::Variant => -2,
        HostObj::Vcf => -3,
        HostObj::ImpactOrder => -4,
        HostObj::Empty => -5,
        HostObj::Math => -6,
    }
}

fn object_of(id: i32) -> Option<HostObj> {
    Some(match id {
        i if i >= 0 => HostObj::Sample(i as u32),
        -1 => HostObj::Info,
        -2 => HostObj::Variant,
        -3 => HostObj::Vcf,
        -4 => HostObj::ImpactOrder,
        -5 => HostObj::Empty,
        _ => return None,
    })
}

fn to_js<'js>(ctx: &Ctx<'js>, v: &Value) -> rquickjs::Result<rquickjs::Value<'js>> {
    use rquickjs::IntoJs;
    Ok(match v {
        Value::Undefined | Value::Closure(_) | Value::Native(_) | Value::Regex(_) => rquickjs::Value::new_undefined(ctx.clone()),
        Value::Null => rquickjs::Value::new_null(ctx.clone()),
        Value::Bool(b) => rquickjs::Value::new_bool(ctx.clone(), *b),
        Value::Num(n) => rquickjs::Value::new_number(ctx.clone(), *n),
        Value::Str(s) => (&**s).into_js(ctx)?,
        Value::Array(a) => {
            let out = rquickjs::Array::new(ctx.clone())?;
            for (i, item) in a.borrow().iter().enumerate() {
                out.set(i, to_js(ctx, item)?)?;
            }
            out.into_value()
        }
        Value::Object(o) => {
            let out = rquickjs::Object::new(ctx.clone())?;
            for (k, item) in o.borrow().iter() {
                out.set(&**k, to_js(ctx, item)?)?;
            }
            out.into_value()
        }
        Value::Host(HostObj::Math) => ctx.globals().get("Math")?,
        Value::Host(obj) => {
            let proxy: Function = ctx.globals().get("__slivar_proxy")?;
            proxy.call((object_id(*obj),))?
        }
    })
}

/// Results only matter as booleans, numbers and strings; anything else is
/// "not true".
fn from_js(v: &rquickjs::Value) -> Value {
    if let Some(b) = v.as_bool() {
        Value::Bool(b)
    } else if let Some(n) = v.as_number() {
        Value::Num(n)
    } else if let Some(s) = v.as_string() {
        Value::str(&s.to_string().unwrap_or_default())
    } else if v.is_null() {
        Value::Null
    } else if v.is_undefined() {
        Value::Undefined
    } else {
        Value::Object(Default::default())
    }
}

fn host_get<'js>(ctx: Ctx<'js>, id: i32, name: String) -> rquickjs::Result<rquickjs::Value<'js>> {
    let Some(obj) = object_of(id) else { return Ok(rquickjs::Value::new_undefined(ctx)) };
    match with_host(|h| h.get(obj, &name)) {
        Some(Ok(Value::Array(a))) => {
            let key = Rc::as_ptr(&a) as usize;
            if let Some(known) = ARRAYS.with(|c| c.borrow().get(&key).map(|(_, v)| v.clone())) {
                return known.restore(&ctx);
            }
            let made = to_js(&ctx, &Value::Array(a.clone()))?;
            ARRAYS.with(|c| {
                let mut cache = c.borrow_mut();
                if cache.len() >= MAX_CACHED_ARRAYS {
                    cache.clear();
                }
                cache.insert(key, (a, Persistent::save(&ctx, made.clone())));
            });
            Ok(made)
        }
        Some(Ok(v)) => to_js(&ctx, &v),
        Some(Err(e)) => Err(rquickjs::Exception::throw_message(&ctx, &e.msg)),
        None => Ok(rquickjs::Value::new_undefined(ctx)),
    }
}

fn host_has(id: i32, name: String) -> bool {
    object_of(id).and_then(|obj| with_host(|h| h.has(obj, &name))).unwrap_or(false)
}

fn host_debug(message: String) {
    let _ = with_host(|h| h.debug(&message));
}

/// Property reads of a slivar object go to the host; `in` asks the host.
/// A property an expression assigns (`INFO.x = 5`) is kept beside the host
/// object until the next evaluation starts.
const BOOTSTRAP: &str = r#"
(function () {
    var cache = {}, assigned = {}, dirty = false;
    var get = __slivar_get, has = __slivar_has;
    var own = Object.prototype.hasOwnProperty;
    globalThis.__slivar_reset = function () { if (dirty) { assigned = {}; dirty = false; } };
    globalThis.__slivar_proxy = function (id) {
        var p = cache[id];
        if (p === undefined) {
            p = new Proxy({}, {
                get: function (target, name) {
                    if (typeof name !== 'string') { return undefined; }
                    if (dirty && own.call(assigned, id) && own.call(assigned[id], name)) { return assigned[id][name]; }
                    return get(id, name);
                },
                has: function (target, name) {
                    if (typeof name !== 'string') { return false; }
                    return (dirty && own.call(assigned, id) && own.call(assigned[id], name)) || has(id, name);
                },
                set: function (target, name, value) {
                    if (!own.call(assigned, id)) { assigned[id] = {}; }
                    assigned[id][name] = value;
                    dirty = true;
                    return true;
                },
                ownKeys: function () { throw new Error("listing the fields of a variant, INFO or sample object is not supported"); },
                deleteProperty: function () { throw new Error("deleting a field of a variant, INFO or sample object is not supported"); }
            });
            cache[id] = p;
        }
        return p;
    };
    globalThis.debug = function (x) { __slivar_debug(String(x)); };
})();
"#;

enum Program {
    /// An expression, compiled once into a function.
    Function(Persistent<Function<'static>>),
    /// Statements whose completion value is the result, in a block so that
    /// `let` and `const` are new for every variant: evaluated from
    /// source each time.
    Statements(String),
    /// A functions file: global, sloppy-mode code.
    Script(String),
}

pub struct Quick {
    context: Context,
    programs: Vec<Program>,
    // Dropped after the context and the functions saved from it.
    _runtime: Runtime,
}

fn message(ctx: &Ctx, e: CaughtError) -> String {
    match e {
        CaughtError::Exception(ex) => {
            let text = ex.message().unwrap_or_default();
            let name: String = ex.get("name").unwrap_or_default();
            if name.is_empty() || name == "Error" { text } else { format!("{name}: {text}") }
        }
        CaughtError::Value(v) => from_js(&v).to_js_string(),
        CaughtError::Error(e) => {
            let _ = ctx;
            e.to_string()
        }
    }
}

impl Drop for Quick {
    fn drop(&mut self) {
        // Saved values must go before the runtime they belong to.
        ARRAYS.with(|c| c.borrow_mut().clear());
        self.programs.clear();
    }
}

impl Quick {
    pub fn new() -> Result<Self, String> {
        let runtime = Runtime::new().map_err(|e| e.to_string())?;
        runtime.set_memory_limit(1 << 30);
        runtime.set_max_stack_size(64 << 20);
        let context = Context::full(&runtime).map_err(|e| e.to_string())?;
        context
            .with(|ctx| -> rquickjs::Result<()> {
                let g = ctx.globals();
                g.set("__slivar_get", Function::new(ctx.clone(), host_get)?)?;
                g.set("__slivar_has", Function::new(ctx.clone(), host_has)?)?;
                g.set("__slivar_debug", Function::new(ctx.clone(), host_debug)?)?;
                ctx.eval::<(), _>(BOOTSTRAP)
            })
            .map_err(|e| format!("could not start QuickJS: {e}"))?;
        Ok(Quick { context, programs: Vec::new(), _runtime: runtime })
    }

    /// Compile a command-line expression (strict mode, as upstream).
    pub fn compile_expression(&mut self, source: &str) -> Result<usize, String> {
        let program = self.context.with(|ctx| {
            let wrapped = format!("(function(){{\"use strict\";__slivar_reset();return (\n{source}\n);}})");
            if let Ok(f) = ctx.eval::<Function, _>(wrapped) {
                return Ok(Program::Function(Persistent::save(&ctx, f)));
            }
            // Not a single expression: statements. Check the syntax without running them.
            let check = format!("(function(){{\"use strict\";\n{source}\n}})");
            match ctx.eval::<Function, _>(check).catch(&ctx) {
                Ok(_) => Ok(Program::Statements(format!("\"use strict\";__slivar_reset();{{\n{source}\n}}"))),
                Err(e) => Err(format!("{}\nexpression was:'{source}'", message(&ctx, e))),
            }
        })?;
        self.programs.push(program);
        Ok(self.programs.len() - 1)
    }

    pub fn compile_script(&mut self, source: &str) -> usize {
        self.programs.push(Program::Script(source.to_string()));
        self.programs.len() - 1
    }

    pub fn set_global(&mut self, name: &str, value: &Value) {
        self.context.with(|ctx| {
            if let Ok(v) = to_js(&ctx, value) {
                let _ = ctx.globals().set(name, v);
            }
        });
    }

    pub fn run(&mut self, id: usize, host: &mut dyn Host) -> JsResult<Value> {
        let _guard = HostGuard::new(host);
        let program = &self.programs[id];
        self.context.with(|ctx| {
            let result: rquickjs::Result<rquickjs::Value> = match program {
                Program::Function(f) => f.clone().restore(&ctx).and_then(|f| f.call(())),
                Program::Statements(source) => ctx.eval(source.as_str()),
                Program::Script(source) => {
                    let mut options = rquickjs::context::EvalOptions::default();
                    options.global = true;
                    options.strict = false;
                    ctx.eval_with_options(source.as_str(), options)
                }
            };
            match result.catch(&ctx) {
                Ok(v) => Ok(from_js(&v)),
                Err(e) => Err(JsError::new(message(&ctx, e))),
            }
        })
    }
}
