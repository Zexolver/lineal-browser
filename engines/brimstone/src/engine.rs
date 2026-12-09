//! The Brimstone engine behind Lineal's JavaScript interface.
//!
//! Brimstone panics on the few constructs it hasn't implemented yet, so every call into it goes
//! through [`contain`]. After a panic the engine's heap can't be trusted: the runtime is marked
//! dead (and its memory is left alone rather than freed).

use std::rc::Rc;
use std::sync::Once;

use brimstone_core::common::error::FormatOptions;
use brimstone_core::common::options::OptionsBuilder;
use brimstone_core::common::wtf_8::Wtf8String;
use brimstone_core::parser::source::Source;
use brimstone_core::runtime::abstract_operations::define_property_or_throw;
use brimstone_core::runtime::builtin_function::BuiltinFunction;
use brimstone_core::runtime::error::type_error;
use brimstone_core::runtime::intrinsics::rust_runtime::RuntimeFunctionPtr;
use brimstone_core::runtime::{
    Arguments, Context, ContextBuilder, EvalResult, Handle, PropertyDescriptor, PropertyKey, Value,
};

use lineal::js::{self, Engine, JsError, MEMORY_LIMIT, bootstrap, contain, host_call};

// (No modules yet: Brimstone can only load them from files on disk.)
pub const ENGINE: Engine =
    Engine { name: "brimstone", create: || Ok(Box::new(Runtime::new()?)), modules: false, wasm: false };

static INIT: Once = Once::new();

struct Runtime {
    cx: Context,
    /// Set after an engine panic: nothing may touch `cx` again.
    dead: Option<String>,
}

fn from_js(value: Handle<Value>) -> Result<js::Value, ()> {
    Ok(if value.is_undefined() {
        js::Value::Undefined
    } else if value.is_null() {
        js::Value::Null
    } else if value.is_bool() {
        js::Value::Bool(value.as_bool())
    } else if value.is_number() {
        js::Value::Num(value.as_number())
    } else if value.is_string() {
        // Lone surrogates become U+FFFD: nothing on the Rust side could use them anyway.
        js::Value::Str(value.as_string().to_wtf8_string().map_err(|_| ())?.to_string())
    } else {
        js::Value::Undefined
    })
}

/// `__host(op, ...args)`: the one function scripts reach Rust through.
fn host(mut cx: Context, _this: Handle<Value>, arguments: Arguments) -> EvalResult<Handle<Value>> {
    let op = arguments.get(cx, 0);
    let op = if op.is_number() { op.as_number() as u32 } else { 0 };
    let mut args = Vec::with_capacity(arguments.len().saturating_sub(1));
    for i in 1..arguments.len() {
        match from_js(arguments.get(cx, i)) {
            Ok(v) => args.push(v),
            Err(()) => return type_error(cx, "host call: out of memory reading a string"),
        }
    }
    match host_call(op, &args) {
        Ok(js::Value::Undefined) => Ok(cx.undefined()),
        Ok(js::Value::Null) => Ok(cx.null()),
        Ok(js::Value::Bool(b)) => Ok(cx.bool(b)),
        Ok(js::Value::Num(n)) => Ok(cx.number(n)),
        Ok(js::Value::Str(s)) => Ok(cx.alloc_string(&s)?.as_value()),
        Err(message) => type_error(cx, &message),
    }
}

fn install_host(mut cx: Context) -> Result<(), String> {
    let oom = |_| "out of memory setting up the host function".to_string();
    let realm = cx.initial_realm();
    let function: RuntimeFunctionPtr = host;
    let id = cx.rust_runtime_functions.register(function).ok_or("too many native functions")?;
    let name = cx.alloc_static_string("__host").map_err(oom)?;
    let key = PropertyKey::string_handle(cx, name).map_err(oom)?;
    let function = BuiltinFunction::create_custom(cx, id, 1, key, realm, None).map_err(oom)?;
    let desc = PropertyDescriptor::non_enumerable_data(function.as_value());
    define_property_or_throw(cx, realm.global_object().as_object(), key, desc)
        .map_err(|_| "cannot define the host function".to_string())?;
    Ok(())
}

impl Runtime {
    fn new() -> Result<Runtime, String> {
        INIT.call_once(brimstone_serialized_heap::init);
        let made = contain(|| -> Result<Context, String> {
            let options = OptionsBuilder::new()
                .min_heap_size(4 * 1024 * 1024)
                .max_heap_size(MEMORY_LIMIT)
                .build()
                .map_err(|e| e.to_string())?;
            let cx = ContextBuilder::new()
                .set_options(Rc::new(options))
                .build()
                .map_err(|_| "out of memory creating the JavaScript context".to_string())?;
            install_host(cx)?;
            Ok(cx)
        });
        let mut runtime = match made {
            Ok(Ok(cx)) => Runtime { cx, dead: None },
            Ok(Err(e)) | Err(e) => return Err(e),
        };
        js::Runtime::eval(&mut runtime, "lineal:dom.js", &bootstrap()).map_err(|e| format!("bootstrap: {e}"))?;
        Ok(runtime)
    }
}

impl js::Runtime for Runtime {
    fn eval(&mut self, name: &str, source: &str) -> Result<(), JsError> {
        if let Some(why) = &self.dead {
            return Err(JsError::Crashed(why.clone()));
        }
        let mut cx = self.cx;
        let outcome = contain(|| {
            let source = Source::new_for_string(name, Wtf8String::from_str(source))
                .map_err(|e| JsError::Thrown(format!("SyntaxError: {e}")))?;
            cx.evaluate_script(Rc::new(source)).map_err(|e| JsError::Thrown(e.format(cx, &FormatOptions::new(false))))
        });
        match outcome {
            Ok(result) => result,
            Err(panic) => {
                self.dead = Some(panic.clone());
                Err(JsError::Crashed(panic))
            }
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // A crashed engine's heap is in an unknown state; freeing it could crash for real.
        if self.dead.is_none() {
            let cx = self.cx;
            let _ = contain(|| cx.drop());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lineal::js::{conformance, install_panic_filter, take_console};

    #[test]
    fn brimstone_passes_the_conformance_checks() {
        install_panic_filter();
        let failures = conformance::run(&ENGINE);
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn brimstone_passes_the_page_checks() {
        install_panic_filter();
        let failures = conformance::run_pages(&ENGINE);
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// Brimstone panics on syntax it hasn't implemented. That must end the script, not Lineal.
    #[test]
    fn an_engine_crash_is_contained() {
        install_panic_filter();
        take_console();
        let mut rt = (ENGINE.create)().unwrap();
        rt.eval("ok.js", "console.log('before')").unwrap();
        let crashed = rt.eval("using.js", "{ using r = { [Symbol.dispose]() {} }; }");
        assert!(matches!(crashed, Err(JsError::Crashed(_))), "{crashed:?}");
        // The runtime refuses further work instead of running on a broken heap...
        assert!(matches!(rt.eval("after.js", "console.log('after')"), Err(JsError::Crashed(_))));
        // ...and a fresh one works.
        let mut fresh = (ENGINE.create)().unwrap();
        fresh.eval("fresh.js", "console.log('fresh')").unwrap();
        let log: Vec<_> = take_console().into_iter().map(|l| l.text).collect();
        assert_eq!(log, ["before", "fresh"]);
    }
}
