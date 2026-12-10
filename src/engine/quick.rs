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
    /// True while an expression has assigned a property of a slivar object.
    static DIRTY: Cell<bool> = const { Cell::new(false) };
    /// The JavaScript function that returns the proxy of a slivar object.
    static PROXY: RefCell<Option<Persistent<Function<'static>>>> = const { RefCell::new(None) };
}

/// Arrays the host no longer holds are dropped from the cache when it
/// reaches this size.
const MAX_CACHED_ARRAYS: usize = 4096;

/// QuickJS's own limits. The stack limit must stay at or below 16 MiB
/// (rquickjs's `MAX_SANE`, 1 << 24): it turns anything larger into "no
/// limit", and deep recursion then overflows the real stack and aborts the
/// process. How many JavaScript calls fit in it depends on the platform and
/// the build: 16 MiB holds about 11,000 in an x86-64 Linux debug build and
/// about 1,700 in an arm64 macOS one, whose unoptimised frames are about
/// 9 KiB per call.
const MEMORY_LIMIT_MB: usize = 1024;
pub const OOM_PREFIX: &str = "QuickJS ran out of memory";
const STACK_LIMIT: usize = 16 << 20;
/// Promise jobs that may throw after one evaluation before the rest are
/// left for the next one.
const MAX_FAILED_JOBS: usize = 1000;

thread_local! {
    /// Bytes QuickJS holds, its limit, and whether the limit was reached.
    static USED: Cell<usize> = const { Cell::new(0) };
    static LIMIT: Cell<usize> = const { Cell::new(usize::MAX) };
    static TRIPPED: Cell<bool> = const { Cell::new(false) };
    /// A QuickJS engine exists on this thread.
    static LIVE: Cell<bool> = const { Cell::new(false) };
}

/// QuickJS's memory comes from here, so that reaching the limit is seen
/// whatever the script does with the error. QuickJS's own limit raises an
/// exception a script can catch, or that frees the memory while unwinding,
/// and its compiler can crash when an allocation fails. Here the first
/// allocation past the limit still succeeds, out of a reserve, and sets a
/// flag; the interrupt handler then stops the script with an error no
/// `catch` sees, and the run ends. Only a request beyond the reserve (one
/// huge string or array) is refused.
struct LimitedAllocator;

fn usable(ptr: *mut u8) -> usize {
    if ptr.is_null() {
        return 0;
    }
    // SAFETY: `ptr` came from malloc, calloc or realloc below.
    #[cfg(target_os = "macos")]
    unsafe {
        libc::malloc_size(ptr as *const libc::c_void)
    }
    #[cfg(not(target_os = "macos"))]
    unsafe {
        libc::malloc_usable_size(ptr as *mut libc::c_void)
    }
}

/// May `extra` more bytes be handed out? Passing the limit sets the flag.
fn admit(extra: usize) -> bool {
    let (used, limit) = (USED.with(Cell::get), LIMIT.with(Cell::get));
    let wanted = used.saturating_add(extra);
    if wanted > limit {
        TRIPPED.with(|t| t.set(true));
        return wanted <= limit.saturating_add(limit / 4).saturating_add(8 << 20);
    }
    true
}

fn account(before: usize, after: usize) {
    USED.with(|u| u.set(u.get().saturating_sub(before).saturating_add(after)));
}

// SAFETY: every pointer returned comes from the C allocator and is released
// or resized through it; `usable_size` asks the same allocator.
unsafe impl rquickjs::allocator::Allocator for LimitedAllocator {
    fn alloc(&mut self, size: usize) -> *mut u8 {
        if !admit(size) {
            return std::ptr::null_mut();
        }
        let p = unsafe { libc::malloc(size) } as *mut u8;
        account(0, usable(p));
        p
    }

    fn calloc(&mut self, count: usize, size: usize) -> *mut u8 {
        match count.checked_mul(size) {
            Some(total) if admit(total) => {
                let p = unsafe { libc::calloc(count, size) } as *mut u8;
                account(0, usable(p));
                p
            }
            _ => std::ptr::null_mut(),
        }
    }

    unsafe fn dealloc(&mut self, ptr: *mut u8) {
        if !ptr.is_null() {
            account(usable(ptr), 0);
            libc::free(ptr as *mut libc::c_void);
        }
    }

    unsafe fn realloc(&mut self, ptr: *mut u8, new_size: usize) -> *mut u8 {
        if ptr.is_null() {
            return self.alloc(new_size);
        }
        if new_size == 0 {
            self.dealloc(ptr);
            return std::ptr::null_mut();
        }
        let before = usable(ptr);
        if new_size > before && !admit(new_size - before) {
            return std::ptr::null_mut();
        }
        let p = libc::realloc(ptr as *mut libc::c_void, new_size) as *mut u8;
        if !p.is_null() {
            account(before, usable(p));
        }
        p
    }

    unsafe fn usable_size(ptr: *mut u8) -> usize {
        usable(ptr)
    }
}

/// Forget the JavaScript copies of arrays only the cache still refers to
/// (the fields of earlier variants). Arrays the host keeps, such as a
/// sample's `kids`, stay, with any change an expression made to them.
fn prune_arrays() {
    ARRAYS.with(|c| c.borrow_mut().retain(|_, (a, _)| Rc::strong_count(a) > 1));
}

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
            let saved = PROXY.with(|p| p.borrow().clone());
            match saved {
                Some(proxy) => proxy.restore(ctx)?.call((object_id(*obj),))?,
                None => rquickjs::Value::new_undefined(ctx.clone()),
            }
        }
    })
}

/// Results only matter as booleans, numbers and strings; anything else is
/// "not true".
fn from_js(v: &rquickjs::Value) -> Value {
    let mut budget = MAX_RESULT_ITEMS;
    from_js_at(v, 0, &mut budget)
}

/// Arrays are copied for printing by `eval`; `expr` only asks whether the
/// result is `true`. The copy is bounded: an array that refers to itself
/// many times over would otherwise grow without limit outside QuickJS's
/// memory limit.
const MAX_RESULT_ITEMS: usize = 10_000;

fn from_js_at(v: &rquickjs::Value, depth: usize, budget: &mut usize) -> Value {
    if let Some(a) = v.as_array().filter(|a| depth < 8 && a.len() <= *budget) {
        *budget -= a.len();
        return Value::array(a.iter::<rquickjs::Value>().map(|item| item.map(|i| from_js_at(&i, depth + 1, budget)).unwrap_or(Value::Undefined)).collect());
    }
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
                    cache.retain(|_, (a, _)| Rc::strong_count(a) > 1);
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
///
/// A property an expression assigns (`INFO.x = 5`, `kid.DP = 0`) is kept
/// beside the host object, and lapses as upstream's own objects lose it:
/// - a pedigree attribute of a sample (`id`, `sex`, `mom`, ...) never;
/// - a genotype attribute (`alts`, `het`, ...) when the sample's number of
///   alternate alleles changes (to 0, 1 or 2 for the attributes other than
///   `alts`: upstream leaves them alone for an uncalled genotype);
/// - any other field of the variant at the next variant;
/// - an invented name when a variant brings a field of that name.
///
/// `sweep` applies these rules; Rust calls it before the first evaluation
/// of a variant, and only while something is assigned (`dirty` tells it).
///
/// The helper functions are removed from the global object once captured, so
/// expressions cannot call or replace them. The script evaluates to the
/// functions Rust needs.
const BOOTSTRAP: &str = r#"
(function () {
    var get = __slivar_get, has = __slivar_has, debug = __slivar_debug, cbrt = __slivar_cbrt, dirty = __slivar_dirty;
    delete globalThis.__slivar_get;
    delete globalThis.__slivar_has;
    delete globalThis.__slivar_debug;
    delete globalThis.__slivar_cbrt;
    delete globalThis.__slivar_dirty;
    // Everything used later is captured now, and the tables have no
    // prototype: a functions file that replaces `Proxy` or adds to
    // `Object.prototype` does not change how slivar's objects behave.
    var ProxyCtor = Proxy, TypeErrorCtor = TypeError, ErrorCtor = Error, StringFn = String;
    var create = Object.create, proto = Object.prototype, toPrimitive = Symbol.toPrimitive;
    function table(names) {
        var t = create(null);
        for (var i = 0; i < names.length; i++) { t[names[i]] = true; }
        return t;
    }
    var cache = create(null), assigned = create(null), nassigned = 0;
    // Names every object answers to (toString, hasOwnProperty, ...).
    var inherited = table(Object.getOwnPropertyNames(proto));
    var pedigree = table(['id', 'sex', 'affected', 'phenotype', 'mom', 'dad', 'kids']);
    var genotype = table(['alts', 'hom_ref', 'het', 'hom_alt', 'unknown']);
    function refuse() { throw new TypeErrorCtor("cannot string coerce Symbol"); }
    function alts(id) { try { return get(id, 'alts'); } catch (e) { return undefined; } }
    function drop(slot, name) {
        delete slot[name];
        if (--nassigned === 0) { dirty(false); }
    }
    function sweep() {
        for (var id in assigned) {
            var slot = assigned[id];
            for (var name in slot) {
                var entry = slot[name];
                if (entry.kind === 0) { continue; }
                if (entry.kind === 1) {
                    // Upstream rewrites `alts` when it changes, and the other
                    // genotype attributes only for a called genotype (0, 1 or 2).
                    var now = alts(+id);
                    if (now !== entry.alts && (name === 'alts' || now === 0 || now === 1 || now === 2)) { drop(slot, name); }
                    continue;
                }
                if (entry.kind === 2 || has(+id, name)) { drop(slot, name); }
            }
        }
    }
    function proxy(id) {
        var p = cache[id];
        if (p === undefined) {
            var sample = id >= 0, plain = id !== -3;
            p = new ProxyCtor({}, {
                get: function (target, name) {
                    if (typeof name !== 'string') { return name === toPrimitive ? refuse : undefined; }
                    if (nassigned > 0) {
                        var slot = assigned[id];
                        if (slot !== undefined && name in slot) { return slot[name].value; }
                    }
                    if (plain && inherited[name] === true && !has(id, name)) { return proto[name]; }
                    return get(id, name);
                },
                has: function (target, name) {
                    if (typeof name !== 'string') { return false; }
                    return (nassigned > 0 && assigned[id] !== undefined && name in assigned[id]) || has(id, name) || (plain && inherited[name] === true);
                },
                set: function (target, name, value) {
                    if (typeof name !== 'string') { return true; }
                    var slot = assigned[id];
                    if (slot === undefined) { slot = assigned[id] = create(null); }
                    if (!(name in slot) && nassigned++ === 0) { dirty(true); }
                    var kind = sample && pedigree[name] === true ? 0 : sample && genotype[name] === true ? 1 : has(id, name) ? 2 : 3;
                    slot[name] = { value: value, kind: kind, alts: kind === 1 ? alts(id) : undefined };
                    return true;
                },
                deleteProperty: function (target, name) {
                    if (typeof name !== 'string') { return true; }
                    var slot = assigned[id];
                    if (slot !== undefined && name in slot) { drop(slot, name); return true; }
                    if (!has(id, name)) { return true; }
                    throw new ErrorCtor("deleting a field of a variant, INFO or sample object is not supported");
                },
                ownKeys: function () { throw new ErrorCtor("listing the fields of a variant, INFO or sample object is not supported"); }
            });
            cache[id] = p;
        }
        return p;
    }
    // Upstream's debug prints the error when its argument cannot be turned
    // into text (a sample, INFO), and the expression goes on.
    globalThis.debug = function (x) {
        var text;
        // No argument: upstream prints an empty line.
        if (arguments.length === 0) { debug(""); return; }
        if (arguments.length > 1) {
            // Several values: joined as the native engine prints them; one that
            // cannot be turned into text is an error, as upstream.
            text = StringFn(x);
            for (var i = 1; i < arguments.length; i++) { text += ", " + StringFn(arguments[i]); }
        } else {
            try { text = StringFn(x); } catch (e) { try { text = StringFn(e); } catch (e2) { text = "error"; } }
        }
        debug(text);
    };
    Math.cbrt = function (x) { return cbrt(+x); };
    return { proxy: proxy, sweep: sweep };
})()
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
    /// Set when the engine can no longer be trusted (a global could not be
    /// set): every later evaluation fails and stops the run.
    broken: Option<String>,
    memory_limit: usize,
    /// Applies the lapsing rules of assigned properties (see `BOOTSTRAP`).
    sweep: Option<Persistent<Function<'static>>>,
    /// A variant was loaded since the last sweep.
    new_variant: bool,
    // Dropped after the context and the functions saved from it.
    _runtime: Runtime,
    // Declared after the runtime, so dropped after it.
    _live: LiveGuard,
}

/// Marks this thread free for another engine once the runtime is gone, and
/// forgets any bytes QuickJS leaked (it does in a few error paths).
struct LiveGuard;

impl Drop for LiveGuard {
    fn drop(&mut self) {
        USED.with(|u| u.set(0));
        TRIPPED.with(|t| t.set(false));
        LIVE.with(|l| l.set(false));
    }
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
        PROXY.with(|p| p.borrow_mut().take());
        self.sweep = None;
        self.programs.clear();
    }
}

/// Check the syntax of `source` as a strict-mode program, without running
/// it. A program is what upstream compiles, so `return true` or a stray
/// closing brace is refused here and not once per variant.
fn check_syntax(ctx: &Ctx, source: &str) -> Result<(), String> {
    let Ok(text) = std::ffi::CString::new(source) else { return Err("SyntaxError: the expression contains a NUL character".to_string()) };
    let flags = rquickjs::qjs::JS_EVAL_TYPE_GLOBAL | rquickjs::qjs::JS_EVAL_FLAG_STRICT | rquickjs::qjs::JS_EVAL_FLAG_COMPILE_ONLY;
    // SAFETY: the buffer is NUL-terminated and outlives the call; the value
    // returned (compiled code, or the exception marker) is released at once.
    let failed = unsafe {
        let raw = ctx.as_raw().as_ptr();
        let v = rquickjs::qjs::JS_Eval(raw, text.as_ptr(), source.len() as _, c"<expression>".as_ptr(), flags as _);
        let failed = rquickjs::qjs::JS_IsException(v);
        rquickjs::qjs::JS_FreeValue(raw, v);
        failed
    };
    if failed {
        return Err(Err::<(), _>(rquickjs::Error::Exception).catch(ctx).map_err(|e| message(ctx, e)).unwrap_err());
    }
    Ok(())
}

impl Quick {
    pub fn new() -> Result<Self, String> {
        // SLIVAR_QUICKJS_MEMORY_MB changes the limit (large cohorts, tests).
        let memory_limit = match std::env::var("SLIVAR_QUICKJS_MEMORY_MB") {
            Err(_) => MEMORY_LIMIT_MB,
            Ok(v) => match v.trim().parse::<usize>() {
                Ok(mb) if (16..=1 << 20).contains(&mb) => mb,
                _ => return Err(format!("SLIVAR_QUICKJS_MEMORY_MB must be a whole number of MiB from 16 to 1048576 (got '{v}')")),
            },
        } << 20;
        // The counters are per thread, so only one QuickJS engine may live on a
        // thread at a time; slivar-rs never needs more.
        if LIVE.with(|l| l.replace(true)) {
            return Err("internal error: a second QuickJS engine on one thread".to_string());
        }
        let live = LiveGuard;
        LIMIT.with(|l| l.set(memory_limit));
        TRIPPED.with(|t| t.set(false));
        let runtime = Runtime::new_with_alloc(LimitedAllocator).map_err(|e| e.to_string())?;
        runtime.set_max_stack_size(STACK_LIMIT);
        // Polled by QuickJS in loops and calls: once the memory limit is
        // reached the script stops at the next check. Code before that check
        // (a `catch` or `finally` block, one long built-in call) still runs,
        // but its result is discarded and the run ends (see `run`).
        runtime.set_interrupt_handler(Some(Box::new(|| TRIPPED.with(Cell::get))));
        let context = Context::full(&runtime).map_err(|e| e.to_string())?;
        DIRTY.with(|d| d.set(false));
        let sweep = context
            .with(|ctx| -> rquickjs::Result<Persistent<Function<'static>>> {
                let g = ctx.globals();
                g.set("__slivar_get", Function::new(ctx.clone(), host_get)?)?;
                g.set("__slivar_has", Function::new(ctx.clone(), host_has)?)?;
                g.set("__slivar_debug", Function::new(ctx.clone(), host_debug)?)?;
                g.set("__slivar_dirty", Function::new(ctx.clone(), |on: bool| DIRTY.with(|d| d.set(on)))?)?;
                // The same cube root as the native engine, whatever C library is linked.
                g.set("__slivar_cbrt", Function::new(ctx.clone(), |x: f64| libm::cbrt(x))?)?;
                let made: rquickjs::Object = ctx.eval(BOOTSTRAP)?;
                let proxy: Function = made.get("proxy")?;
                PROXY.with(|p| *p.borrow_mut() = Some(Persistent::save(&ctx, proxy)));
                let sweep: Function = made.get("sweep")?;
                Ok(Persistent::save(&ctx, sweep))
            })
            .map_err(|e| format!("could not start QuickJS: {e}"))?;
        Ok(Quick { context, programs: Vec::new(), sweep: Some(sweep), new_variant: false, broken: None, memory_limit, _runtime: runtime, _live: live })
    }

    /// A new variant is loaded: assigned properties lapse as described at
    /// `BOOTSTRAP`, and arrays of the previous variant are forgotten.
    pub fn begin_variant(&mut self) {
        self.new_variant = true;
        if ARRAYS.with(|c| c.borrow().len()) >= 256 {
            prune_arrays();
        }
    }

    /// The error that ends the run once the memory limit was reached.
    fn out_of_memory(&mut self) -> Option<JsError> {
        if !TRIPPED.with(Cell::get) {
            return None;
        }
        let why = format!("{OOM_PREFIX} (limit {} MiB; SLIVAR_QUICKJS_MEMORY_MB changes it)", self.memory_limit >> 20);
        self.broken = Some(why.clone());
        Some(JsError { msg: why, unsupported: true })
    }

    /// Compile a command-line expression (strict mode, as upstream).
    pub fn compile_expression(&mut self, source: &str) -> Result<usize, String> {
        let compiled = self.context.with(|ctx| {
            check_syntax(&ctx, source).map_err(|e| format!("{e}\nexpression was:'{source}'"))?;
            let shape = super::js::program_shape(source);
            if shape.single_expression {
                // A strict function: `this` is undefined, as upstream. (`arguments`
                // exists here and not upstream; an arrow function would hide it
                // but make `this` the global object.) Only a program that is one
                // expression statement may be wrapped: `function f(){} (x)` or
                // `{} -1 < x` would change meaning inside `return (...)`.
                let wrapped = format!("(function(){{\"use strict\";return (\n{source}\n);}})");
                if let Ok(f) = ctx.eval::<Function, _>(wrapped) {
                    return Ok::<_, String>(Program::Function(Persistent::save(&ctx, f)));
                }
            }
            // Statements. With `let`, `const` or `class` at the top they go in a
            // block, or the second variant would fail with "redeclaration";
            // without, they run as a plain program so that a function declared
            // here is visible to the other expressions, as upstream.
            Ok(Program::Statements(if shape.lexical { format!("\"use strict\";{{\n{source}\n}}") } else { format!("\"use strict\";\n{source}") }))
        });
        // Checked before the compile error: reaching the limit while compiling
        // must stop the run, not read as a syntax error.
        if let Some(e) = self.out_of_memory() {
            return Err(e.msg);
        }
        let program = compiled?;
        self.programs.push(program);
        Ok(self.programs.len() - 1)
    }

    pub fn compile_script(&mut self, source: &str) -> usize {
        self.programs.push(Program::Script(source.to_string()));
        self.programs.len() - 1
    }

    pub fn set_global(&mut self, name: &str, value: &Value) {
        let done = self.context.with(|ctx| to_js(&ctx, value).and_then(|v| ctx.globals().set(name, v)).is_ok());
        if !done && self.broken.is_none() {
            // Carrying on would evaluate against the previous value: the
            // samples of another trio or family.
            self.broken = Some(format!("QuickJS could not set `{name}` (out of memory?)"));
        }
        let _ = self.out_of_memory();
    }

    pub fn run(&mut self, id: usize, host: &mut dyn Host) -> JsResult<Value> {
        if let Some(why) = &self.broken {
            return Err(JsError { msg: why.clone(), unsupported: true });
        }
        let _guard = HostGuard::new(host);
        let program = &self.programs[id];
        let sweep = if std::mem::take(&mut self.new_variant) && DIRTY.with(Cell::get) { self.sweep.clone() } else { None };
        let result = self.context.with(|ctx| {
            if let Some(sweep) = sweep {
                if let Err(e) = sweep.restore(&ctx).and_then(|f| f.call::<_, ()>(())).catch(&ctx) {
                    return Err(format!("could not update the assigned properties: {}", message(&ctx, e)));
                }
            }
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
            let outcome = match result.catch(&ctx) {
                Ok(v) => Ok(from_js(&v)),
                Err(e) => Err(message(&ctx, e)),
            };
            // Promise reactions and async functions: run what was queued, so
            // that it is freed. Nothing waits for their results; a job that
            // throws is dropped and the next ones still run.
            for _ in 0..MAX_FAILED_JOBS {
                if ctx.drain_jobs().is_ok() {
                    break;
                }
            }
            outcome
        });
        // Whatever the script did with it, reaching the limit ends the run:
        // the result may come from a half-finished evaluation.
        if let Some(e) = self.out_of_memory() {
            return Err(e);
        }
        result.map_err(JsError::new)
    }
}
