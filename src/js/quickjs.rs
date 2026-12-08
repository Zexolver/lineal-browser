//! The QuickJS backend (QuickJS-NG through `rquickjs`).

use rquickjs::context::EvalOptions;
use rquickjs::convert::Coerced;
use rquickjs::function::Rest;
use rquickjs::{CatchResultExt, CaughtError, Context, Function, Object};

use super::{Engine, JsError, MEMORY_LIMIT, console_push};

pub const ENGINE: Engine = Engine { name: "quickjs", create: || Ok(Box::new(Runtime::new()?)) };

struct Runtime {
    // Kept alive for as long as the context.
    _rt: rquickjs::Runtime,
    ctx: Context,
}

impl Runtime {
    fn new() -> Result<Runtime, String> {
        let rt = rquickjs::Runtime::new().map_err(|e| e.to_string())?;
        rt.set_memory_limit(MEMORY_LIMIT);
        rt.set_max_stack_size(4 * 1024 * 1024);
        let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
        ctx.with(|ctx| -> rquickjs::Result<()> {
            let console = Object::new(ctx.clone())?;
            for level in ["log", "info", "warn", "error", "debug"] {
                let log = Function::new(ctx.clone(), move |args: Rest<Coerced<String>>| {
                    let parts: Vec<String> = args.0.into_iter().map(|c| c.0).collect();
                    console_push(level, parts.join(" "));
                })?;
                console.set(level, log)?;
            }
            ctx.globals().set("console", console)
        })
        .map_err(|e| e.to_string())?;
        Ok(Runtime { _rt: rt, ctx })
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
                    // `message()` has no error name; the value's string form does ("TypeError: x").
                    let full = ex.as_object().get::<_, Coerced<String>>("name").map(|n| n.0).unwrap_or_default();
                    JsError::Thrown(if full.is_empty() { text } else { format!("{full}: {text}") })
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
