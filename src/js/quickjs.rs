//! The QuickJS backend (QuickJS-NG through `rquickjs`).

use rquickjs::context::EvalOptions;
use rquickjs::convert::Coerced;
use rquickjs::function::Rest;
use rquickjs::{CatchResultExt, CaughtError, Context, Ctx, Exception, Function, IntoJs};

use super::{Engine, JsError, MEMORY_LIMIT, Value, bootstrap, host_call};

pub const ENGINE: Engine = Engine { name: "quickjs", create: || Ok(Box::new(Runtime::new()?)) };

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

impl Runtime {
    fn new() -> Result<Runtime, String> {
        let rt = rquickjs::Runtime::new().map_err(|e| e.to_string())?;
        rt.set_memory_limit(MEMORY_LIMIT);
        rt.set_max_stack_size(4 * 1024 * 1024);
        let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
        ctx.with(|ctx| ctx.globals().set("__host", Function::new(ctx.clone(), host)?)).map_err(|e| e.to_string())?;
        let mut runtime = Runtime { _rt: rt, ctx };
        super::Runtime::eval(&mut runtime, "lineal:dom.js", &bootstrap()).map_err(|e| format!("bootstrap: {e}"))?;
        Ok(runtime)
    }
}

impl super::Runtime for Runtime {
    fn eval(&mut self, name: &str, source: &str) -> Result<(), JsError> {
        self.ctx.with(|ctx| {
            let mut options = EvalOptions::default();
            options.filename = Some(name.to_owned());
            options.strict = false;
            let result = ctx.eval_with_options::<(), _>(source, options).catch(&ctx).map_err(|e| match e {
                CaughtError::Exception(ex) => {
                    let text = ex.message().unwrap_or_default();
                    let name = ex.as_object().get::<_, Coerced<String>>("name").map(|n| n.0).unwrap_or_default();
                    JsError::Thrown(if name.is_empty() { text } else { format!("{name}: {text}") })
                }
                CaughtError::Value(v) => {
                    JsError::Thrown(v.get::<Coerced<String>>().map(|s| s.0).unwrap_or_else(|_| "uncaught".into()))
                }
                CaughtError::Error(e) => JsError::Thrown(e.to_string()),
            });
            // Promise reactions and async function continuations. A job that throws only ends
            // that job (an unhandled rejection), not the ones after it.
            while ctx.drain_jobs().is_err() {}
            result
        })
    }
}
