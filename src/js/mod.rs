//! JavaScript, behind one small interface so engines can be swapped.
//!
//! Everything in Lineal talks to a [`Runtime`] trait object, made by an [`Engine`]. Two engines
//! implement it, each in a build of its own:
//!
//! * QuickJS (C, compiled from source into the binary; the lightest on memory): this package
//!   with `--features js-quickjs`;
//! * Brimstone (pure Rust): the separate package in `engines/brimstone`, which needs dependency
//!   pins of its own and so keeps its own lockfile.
//!
//! A plain build has no engine and no JavaScript at all.
//!
//! This is the first step: a runtime can evaluate scripts, keeps its globals between them, runs
//! promise jobs, and scripts can call into Rust (`console.*`). Pages don't use it yet.

use std::cell::{Cell, RefCell};

pub mod conformance;
#[cfg(feature = "js-quickjs")]
mod quickjs;

/// Scripts get at most this much memory.
pub const MEMORY_LIMIT: usize = 256 * 1024 * 1024;

/// One JavaScript world: its globals live as long as it does.
pub trait Runtime {
    /// Runs a classic script, then every promise job it queued.
    fn eval(&mut self, name: &str, source: &str) -> Result<(), JsError>;
}

/// A JavaScript engine Lineal can be built with.
#[derive(Clone, Copy)]
pub struct Engine {
    pub name: &'static str,
    pub create: fn() -> Result<Box<dyn Runtime>, String>,
}

/// The engine compiled into this package, if any.
pub fn builtin() -> Option<Engine> {
    #[cfg(feature = "js-quickjs")]
    return Some(quickjs::ENGINE);
    #[cfg(not(feature = "js-quickjs"))]
    None
}

#[derive(Debug, Clone, PartialEq)]
pub enum JsError {
    /// The script threw, or didn't parse: the page's own problem, and the runtime carries on.
    Thrown(String),
    /// The engine itself failed. The runtime is unusable afterwards (the browser is fine).
    Crashed(String),
}

impl std::fmt::Display for JsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JsError::Thrown(m) => write!(f, "{m}"),
            JsError::Crashed(m) => write!(f, "JavaScript engine failure: {m}"),
        }
    }
}

/// One `console.*` call from a script.
#[derive(Debug, Clone, PartialEq)]
pub struct ConsoleLine {
    pub level: &'static str,
    pub text: String,
}

thread_local! {
    // Engine callbacks are plain function pointers, so what scripts hand to Rust is collected
    // per thread (a runtime never leaves the thread it was made on).
    static CONSOLE: RefCell<Vec<ConsoleLine>> = const { RefCell::new(Vec::new()) };
    static IN_ENGINE: Cell<bool> = const { Cell::new(false) };
    static LAST_PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// For engine backends: records one `console.*` call.
pub fn console_push(level: &'static str, text: String) {
    CONSOLE.with_borrow_mut(|c| {
        // A script logging in a loop must not eat the machine's memory.
        if c.len() < 10_000 {
            c.push(ConsoleLine { level, text });
        }
    });
}

/// Everything scripts logged on this thread since the last call.
pub fn take_console() -> Vec<ConsoleLine> {
    CONSOLE.with_borrow_mut(std::mem::take)
}

/// Makes panics that happen inside an engine silent (they are caught and reported as
/// [`JsError::Crashed`]); any other panic still reaches the hook that was installed before.
/// Call again after anything else replaces the panic hook.
pub fn install_panic_filter() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if IN_ENGINE.get() {
            let message = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic".into());
            let place = info.location().map(|l| format!(" ({}:{})", l.file(), l.line())).unwrap_or_default();
            LAST_PANIC.set(Some(format!("{message}{place}")));
        } else {
            previous(info);
        }
    }));
}

/// For engine backends written in Rust: runs engine code, turning a panic inside it into an error
/// instead of ending the process. Only works in builds whose panics unwind.
pub fn contain<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    let was = IN_ENGINE.replace(true);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    IN_ENGINE.set(was);
    result.map_err(|_| LAST_PANIC.take().unwrap_or_else(|| "panic".into()))
}

#[cfg(all(test, feature = "js-quickjs"))]
mod tests {
    #[test]
    fn quickjs_passes_the_conformance_checks() {
        let failures = super::conformance::run(&super::quickjs::ENGINE);
        assert!(failures.is_empty(), "{failures:#?}");
    }
}
