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
use brimstone_core::runtime::intrinsics::intrinsics::Intrinsic;
use brimstone_core::runtime::intrinsics::rust_runtime::RuntimeFunctionPtr;
use brimstone_core::runtime::object_value::ObjectValue;
use brimstone_core::runtime::ordinary_object::ObjectBuilder;
use brimstone_core::runtime::{
    Arguments, Context, ContextBuilder, EvalResult, Handle, PropertyDescriptor, PropertyKey, Value, to_string,
};

use lineal::js::{Engine, JsError, MEMORY_LIMIT, console_push, contain};

pub const ENGINE: Engine = Engine { name: "brimstone", create: || Ok(Box::new(Runtime::new()?)) };

static INIT: Once = Once::new();

struct Runtime {
    cx: Context,
    /// Set after an engine panic: nothing may touch `cx` again.
    dead: Option<String>,
}

fn emit(cx: Context, arguments: Arguments, level: &'static str) -> EvalResult<Handle<Value>> {
    let mut parts = Vec::with_capacity(arguments.len());
    for i in 0..arguments.len() {
        let text = to_string(cx, arguments.get(cx, i))?;
        // Lone surrogates become U+FFFD: the terminal could not show them anyway.
        parts.push(text.to_wtf8_string()?.to_string());
    }
    console_push(level, parts.join(" "));
    Ok(cx.undefined())
}

fn console_log(cx: Context, _this: Handle<Value>, a: Arguments) -> EvalResult<Handle<Value>> {
    emit(cx, a, "log")
}
fn console_info(cx: Context, _this: Handle<Value>, a: Arguments) -> EvalResult<Handle<Value>> {
    emit(cx, a, "info")
}
fn console_warn(cx: Context, _this: Handle<Value>, a: Arguments) -> EvalResult<Handle<Value>> {
    emit(cx, a, "warn")
}
fn console_error(cx: Context, _this: Handle<Value>, a: Arguments) -> EvalResult<Handle<Value>> {
    emit(cx, a, "error")
}
fn console_debug(cx: Context, _this: Handle<Value>, a: Arguments) -> EvalResult<Handle<Value>> {
    emit(cx, a, "debug")
}

/// Replaces Brimstone's own `console` (which prints to the terminal Lineal is drawing on).
fn install_console(mut cx: Context) -> Result<(), String> {
    let oom = |_| "out of memory setting up console".to_string();
    let realm = cx.initial_realm();
    let proto = realm.get_intrinsic(Intrinsic::ObjectPrototype);
    let console = ObjectBuilder::<ObjectValue>::new(cx).proto(proto).build().map_err(oom)?.to_handle();
    let functions: [(&'static str, RuntimeFunctionPtr); 5] = [
        ("log", console_log),
        ("info", console_info),
        ("warn", console_warn),
        ("error", console_error),
        ("debug", console_debug),
    ];
    for (name, function) in functions {
        let id = cx.rust_runtime_functions.register(function).ok_or("too many native functions")?;
        let name = cx.alloc_static_string(name).map_err(oom)?;
        let key = PropertyKey::string_handle(cx, name).map_err(oom)?;
        let function = BuiltinFunction::create_custom(cx, id, 0, key, realm, None).map_err(oom)?;
        let desc = PropertyDescriptor::non_enumerable_data(function.as_value());
        define_property_or_throw(cx, console, key, desc).map_err(|_| "cannot define console method")?;
    }
    let name = cx.alloc_static_string("console").map_err(oom)?;
    let key = PropertyKey::string_handle(cx, name).map_err(oom)?;
    let desc = PropertyDescriptor::non_enumerable_data(console.as_value());
    define_property_or_throw(cx, realm.global_object().as_object(), key, desc)
        .map_err(|_| "cannot define console".to_string())?;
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
            install_console(cx)?;
            Ok(cx)
        });
        match made {
            Ok(Ok(cx)) => Ok(Runtime { cx, dead: None }),
            Ok(Err(e)) | Err(e) => Err(e),
        }
    }
}

impl lineal::js::Runtime for Runtime {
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
