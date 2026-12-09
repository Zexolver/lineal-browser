//! The QuickJS backend (QuickJS-NG through `rquickjs`).

use rquickjs::context::EvalOptions;
use rquickjs::convert::Coerced;
use rquickjs::function::Rest;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::promise::PromiseState;
use rquickjs::{CatchResultExt, CaughtError, Context, Ctx, Exception, Function, IntoJs, Module};

use super::{Engine, JsError, MEMORY_LIMIT, Value, bootstrap, host_call, host_load_module, host_resolve_module};

pub const ENGINE: Engine =
    Engine { name: "quickjs", create: || Ok(Box::new(Runtime::new()?)), modules: true, wasm: true };

struct Runtime {
    // Kept alive for as long as the context.
    _rt: rquickjs::Runtime,
    ctx: Context,
}

fn from_js(value: &rquickjs::Value<'_>) -> Value {
    if value.is_null() {
        Value::Null
    } else if let Some(b) = value.as_bool() {
        Value::Bool(b)
    } else if let Some(n) = value.as_number() {
        Value::Num(n)
    } else if let Some(s) = value.as_string() {
        Value::Str(s.to_string().unwrap_or_default())
    } else {
        Value::Undefined
    }
}

fn to_js<'js>(ctx: &Ctx<'js>, value: Value) -> rquickjs::Result<rquickjs::Value<'js>> {
    match value {
        Value::Undefined => Ok(rquickjs::Value::new_undefined(ctx.clone())),
        Value::Null => Ok(rquickjs::Value::new_null(ctx.clone())),
        Value::Bool(b) => b.into_js(ctx),
        Value::Num(n) => n.into_js(ctx),
        Value::Str(s) => s.into_js(ctx),
    }
}

/// `__host(op, ...args)`: the one function scripts reach Rust through.
fn host<'js>(ctx: Ctx<'js>, op: u32, args: Rest<rquickjs::Value<'js>>) -> rquickjs::Result<rquickjs::Value<'js>> {
    let args: Vec<Value> = args.0.iter().map(from_js).collect();
    match host_call(op, &args) {
        Ok(value) => to_js(&ctx, value),
        Err(message) => Err(Exception::throw_message(&ctx, &message)),
    }
}

/// Module loading, answered by the page (see `Host::resolve_module` / `load_module`).
struct Modules;

impl Resolver for Modules {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        host_resolve_module(name, base).map_err(|message| Exception::throw_type(ctx, &message))
    }
}

impl Loader for Modules {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js>> {
        let source = host_load_module(name).map_err(|message| Exception::throw_type(ctx, &message))?;
        declare(ctx, name, source)
    }
}

/// Compiles a module and gives it its `import.meta.url`.
fn declare<'js>(ctx: &Ctx<'js>, url: &str, source: impl Into<Vec<u8>>) -> rquickjs::Result<Module<'js>> {
    let module = Module::declare(ctx.clone(), url, source)?;
    module.meta()?.set("url", url)?;
    Ok(module)
}

thread_local! {
    // Promises that were rejected with nobody listening: (the promise's identity, what it was
    // rejected with). An entry leaves again if a handler is attached later.
    static REJECTED: std::cell::RefCell<Vec<(usize, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn identity(value: &rquickjs::Value<'_>) -> usize {
    // SAFETY: only the object's address is read, as a number to compare with.
    unsafe { rquickjs::qjs::JS_VALUE_GET_PTR(value.as_raw()) as usize }
}

/// Reports rejections that are still unhandled now that the promise jobs have run.
fn report_rejections() {
    for (_, reason) in REJECTED.with_borrow_mut(std::mem::take) {
        let args = [Value::Str("error".into()), Value::Str(format!("Uncaught (in promise) {reason}"))];
        let _ = host_call(super::op::CONSOLE, &args);
    }
}

/// What a script threw, as text ("TypeError: x is not a function").
fn describe(error: CaughtError<'_>) -> String {
    match error {
        CaughtError::Exception(ex) => {
            let text = ex.message().unwrap_or_default();
            let name = ex.as_object().get::<_, Coerced<String>>("name").map(|n| n.0).unwrap_or_default();
            let head = if name.is_empty() { text } else { format!("{name}: {text}") };
            // With where it was thrown, which is what makes a page's error something to go on.
            let frames: String = ex
                .stack()
                .map(|stack| {
                    stack
                        .lines()
                        .map(str::trim)
                        .filter(|l| l.starts_with("at "))
                        .take(4)
                        .map(|f| format!("\n    {f}"))
                        .collect()
                })
                .unwrap_or_default();
            head + &frames
        }
        CaughtError::Value(v) => v.get::<Coerced<String>>().map(|s| s.0).unwrap_or_else(|_| "uncaught".into()),
        CaughtError::Error(e) => e.to_string(),
    }
}

/// Bytes that belong to Rust (a WebAssembly memory), lent to a script as an ArrayBuffer.
struct Lent(*mut u8, usize);

// SAFETY: the bytes stay valid until the buffer is detached (dom.js does so before they move)
// or the runtime is gone (pages drop their runtime before their WebAssembly); see
// `super::set_external_buffer`. Dropping a `Lent` frees nothing.
unsafe impl rquickjs::ArrayBufferSource for Lent {
    fn as_ptr(&self) -> *mut u8 {
        self.0
    }
    fn len(&self) -> usize {
        self.1
    }
}

fn external_buffer<'js>(ctx: Ctx<'js>, id: f64) -> rquickjs::Result<rquickjs::Value<'js>> {
    match super::external_buffer(id as u64) {
        Some((ptr, len)) if !ptr.is_null() || len == 0 => {
            // A zero-length view still needs somewhere to point.
            let ptr = if len == 0 { std::ptr::NonNull::<u8>::dangling().as_ptr() } else { ptr };
            Ok(rquickjs::ArrayBuffer::from_source(ctx, Lent(ptr, len))?.into_value())
        }
        _ => Ok(rquickjs::Value::new_undefined(ctx)),
    }
}

fn detach(value: rquickjs::Value<'_>) {
    if let Some(mut buffer) = rquickjs::ArrayBuffer::from_value(value) {
        buffer.detach();
    }
}

impl Runtime {
    fn new() -> Result<Runtime, String> {
        let rt = rquickjs::Runtime::new().map_err(|e| e.to_string())?;
        rt.set_memory_limit(MEMORY_LIMIT);
        rt.set_max_stack_size(4 * 1024 * 1024);
        rt.set_loader(Modules, Modules);
        rt.set_interrupt_handler(Some(Box::new(super::interrupted)));
        rt.set_host_promise_rejection_tracker(Some(Box::new(|ctx, promise, reason, handled| {
            let id = identity(&promise);
            if handled {
                REJECTED.with_borrow_mut(|list| list.retain(|(p, _)| *p != id));
            } else {
                let text = describe(Err::<(), _>(ctx.throw(reason)).catch(&ctx).unwrap_err());
                REJECTED.with_borrow_mut(|list| {
                    // An older entry at this address is a promise that has since been freed (its
                    // memory was reused): nothing can handle it any more, so it must not be
                    // mistaken for this one.
                    for entry in list.iter_mut().filter(|(p, _)| *p == id) {
                        entry.0 = 0;
                    }
                    list.push((id, text));
                });
            }
        })));
        let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
        ctx.with(|ctx| {
            ctx.globals().set("__host", Function::new(ctx.clone(), host)?)?;
            // WebAssembly memories: an ArrayBuffer over bytes Rust owns, and taking one back.
            ctx.globals().set("__hostBuffer", Function::new(ctx.clone(), external_buffer)?)?;
            ctx.globals().set("__hostDetach", Function::new(ctx.clone(), detach)?)
        })
        .map_err(|e| e.to_string())?;
        let mut runtime = Runtime { _rt: rt, ctx };
        super::Runtime::eval(&mut runtime, "lineal:dom.js", &bootstrap()).map_err(|e| format!("bootstrap: {e}"))?;
        Ok(runtime)
    }
}

impl super::Runtime for Runtime {
    fn memory(&self) -> Option<(usize, usize)> {
        let usage = self._rt.memory_usage();
        Some((usage.malloc_size.max(0) as usize, usage.obj_count.max(0) as usize))
    }

    fn eval(&mut self, name: &str, source: &str) -> Result<(), JsError> {
        self.ctx.with(|ctx| {
            let mut options = EvalOptions::default();
            options.filename = Some(name.to_owned());
            options.strict = false;
            let result =
                ctx.eval_with_options::<(), _>(source, options).catch(&ctx).map_err(|e| JsError::Thrown(describe(e)));
            // Promise reactions and async function continuations. A job that throws only ends
            // that job (an unhandled rejection), not the ones after it.
            while ctx.drain_jobs().is_err() {}
            report_rejections();
            result
        })
    }

    fn eval_module(&mut self, url: &str, source: &str) -> Result<(), JsError> {
        self.ctx.with(|ctx| {
            let started = declare(&ctx, url, source).and_then(|module| module.eval()).catch(&ctx);
            while ctx.drain_jobs().is_err() {}
            let (_module, promise) = started.map_err(|e| JsError::Thrown(describe(e)))?;
            // Settled already unless the module awaits something that comes later (then a
            // failure shows up as an unhandled rejection instead).
            if let PromiseState::Rejected = promise.state()
                && let Some(Err(error)) = promise.result::<rquickjs::Value>()
            {
                let id = identity(promise.as_value());
                REJECTED.with_borrow_mut(|list| list.retain(|(p, _)| *p != id));
                report_rejections();
                return Err(JsError::Thrown(describe(Err::<(), _>(error).catch(&ctx).unwrap_err())));
            }
            report_rejections();
            Ok(())
        })
    }
}
