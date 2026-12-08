//! What Lineal expects of any JavaScript engine, as checks both builds run against their engine.

use super::{Engine, JsError, take_console};

type Check = fn(&Engine) -> Result<(), String>;
/// A script's result plus the `(level, text)` lines it logged.
type Outcome = (Result<(), JsError>, Vec<(&'static str, String)>);

/// Runs every check against `engine`; returns a description of each failure (empty = all pass).
pub fn run(engine: &Engine) -> Vec<String> {
    let checks: [(&str, Check); 7] = [
        ("scripts run and call into Rust", calls_into_rust),
        ("console levels are kept", console_levels),
        ("globals persist between scripts", globals_persist),
        ("promise jobs run before eval returns", promise_jobs),
        ("thrown and syntax errors are reported and survivable", errors),
        ("modern syntax real bundles rely on", modern_syntax),
        ("values print like string conversion", printing),
    ];
    checks.iter().filter_map(|(name, check)| check(engine).err().map(|e| format!("{name}: {e}"))).collect()
}

/// Evaluates the scripts in order in one fresh runtime; returns the last result and all output.
fn eval(engine: &Engine, scripts: &[&str]) -> Result<Outcome, String> {
    take_console();
    let mut rt = (engine.create)()?;
    let mut last = Ok(());
    for (i, source) in scripts.iter().enumerate() {
        last = rt.eval(&format!("check{i}.js"), source);
    }
    Ok((last, take_console().into_iter().map(|l| (l.level, l.text)).collect()))
}

fn expect_log(engine: &Engine, scripts: &[&str], want: &[&str]) -> Result<(), String> {
    let (result, log) = eval(engine, scripts)?;
    let got: Vec<&str> = log.iter().map(|(_, t)| t.as_str()).collect();
    match result {
        Ok(()) if got == want => Ok(()),
        Ok(()) => Err(format!("logged {got:?}, expected {want:?}")),
        Err(e) => Err(format!("failed with {e:?}")),
    }
}

fn calls_into_rust(e: &Engine) -> Result<(), String> {
    expect_log(e, &["console.log('sum', 1 + 2, [1, 2].map(x => x * 2).join('-'))"], &["sum 3 2-4"])
}

fn console_levels(e: &Engine) -> Result<(), String> {
    let script = "console.log('a'); console.warn('b'); console.error('c'); console.info('d'); console.debug('e')";
    let (result, log) = eval(e, &[script])?;
    result.map_err(|e| format!("{e:?}"))?;
    let want = [("log", "a"), ("warn", "b"), ("error", "c"), ("info", "d"), ("debug", "e")];
    let got: Vec<(&str, &str)> = log.iter().map(|(l, t)| (*l, t.as_str())).collect();
    if got == want { Ok(()) } else { Err(format!("got {got:?}")) }
}

fn globals_persist(e: &Engine) -> Result<(), String> {
    expect_log(e, &["var counter = 1; function bump() { return ++counter; }", "bump(); console.log(counter)"], &["2"])
}

fn promise_jobs(e: &Engine) -> Result<(), String> {
    let script = "Promise.resolve(7).then(v => console.log('then', v)); \
                  (async () => { await null; console.log('async done'); })(); console.log('sync')";
    expect_log(e, &[script], &["sync", "then 7", "async done"])
}

fn errors(e: &Engine) -> Result<(), String> {
    take_console();
    let mut rt = (e.create)()?;
    match rt.eval("boom.js", "throw new TypeError('nope')") {
        Err(JsError::Thrown(m)) if m.contains("TypeError") && m.contains("nope") => {}
        other => return Err(format!("a thrown TypeError gave {other:?}")),
    }
    match rt.eval("bad.js", "let = = 1;") {
        Err(JsError::Thrown(m)) if m.contains("SyntaxError") => {}
        other => return Err(format!("a syntax error gave {other:?}")),
    }
    // The runtime is still good afterwards.
    rt.eval("ok.js", "console.log('still alive')").map_err(|e| format!("after errors: {e:?}"))?;
    match take_console().first() {
        Some(line) if line.text == "still alive" => Ok(()),
        other => Err(format!("after errors logged {other:?}")),
    }
}

fn modern_syntax(e: &Engine) -> Result<(), String> {
    let script = r#"
        class A { #p = 2; static s = 3; get v() { return this.#p; } call() { return this.#f?.(); } #f = () => 5; }
        const a = new A(), o = { x: { y: null } };
        let z = o?.x?.y ?? 'dflt'; z &&= z + '!';
        const { v, ...rest } = { v: a.v, m: 1, n: 2 };
        function* g() { yield* [1, 2, 3]; }
        console.log(v + A.s + a.call(), z, Object.keys(rest).length, [...g()].at(-1),
            /(?<=a)b/.test('ab'), 'a-b'.replaceAll('-', ''), (2n ** 70n).toString().length,
            JSON.stringify(new Map([[1, 2]]).get(1)), typeof Proxy, typeof WeakRef);
    "#;
    expect_log(e, &[script], &["10 dflt! 2 3 true ab 22 2 function function"])
}

fn printing(e: &Engine) -> Result<(), String> {
    expect_log(
        e,
        &["console.log(1.5, true, null, undefined, 'é👍', [1, [2, 3]], -0)"],
        &["1.5 true null undefined é👍 1,2,3 0"],
    )
}
