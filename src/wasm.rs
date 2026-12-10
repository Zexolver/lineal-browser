//! WebAssembly for pages, on the wasmi interpreter.
//!
//! The JavaScript side (`WebAssembly` in `js/dom.js`) holds modules, instances, functions,
//! memories, tables and globals as numbered handles into this. Values cross as text tokens:
//! numbers as JavaScript writes them, `i<n>` for an i64, `x<n>` for an externref (a numbered
//! JavaScript value), `f<n>` for a funcref (a function handle), `n` for null.
//!
//! A call into wasm can reach an import, which is a JavaScript function: the call is then
//! suspended and its state kept here, JavaScript runs the import and resumes the call with
//! what it returned. So a "step" either finishes (`r`) or asks for an import (`c`).
//!
//! JavaScript sees a memory's bytes directly: the engine makes an `ArrayBuffer` over them (see
//! [`crate::js::set_external_buffer`]). Growing a memory can move its bytes, so after each step
//! the memories are looked at again; if any moved or changed size, the generation number in the
//! step's answer changes and JavaScript drops (detaches) the buffers it had.

use std::collections::HashMap;
use std::fmt;

use wasmi::{
    Engine, Extern, ExternRef, ExternType, Func, FuncType, Global, Linker, Memory, MemoryType, Module, Mutability,
    Nullable, Ref, ResumableCall, ResumableCallHostTrap, Store, StoreLimits, StoreLimitsBuilder, Table, TableType, Val,
};
use wasmi::{RefType, ValType};

/// What a page's wasm may use at most, memory and tables together per page.
const MEMORY_LIMIT: usize = 512 * 1024 * 1024;

/// An import was called: the host error that suspends the call until JavaScript has run it.
#[derive(Debug)]
struct ImportCall {
    link: u64,
    index: usize,
    args: Vec<Val>,
}

impl fmt::Display for ImportCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "an import was called where it cannot be (while the module starts)")
    }
}

impl wasmi_core::HostError for ImportCall {}

struct Suspended {
    call: ResumableCallHostTrap,
    /// The results the outermost function returns.
    results: Vec<ValType>,
}

/// A group of wasm objects that only work together (an instance and what it imports and makes,
/// or a memory, table or global made on its own): one wasmi store, which can't free anything in
/// it. Once JavaScript has let go of every handle into it, the whole store is dropped: pages make
/// instances by the thousand (Brave Search's bot check makes one for every hash it computes).
struct Space {
    store: Store<StoreLimits>,
    /// Handles JavaScript holds into it.
    live: usize,
    /// The links (sets of JavaScript functions imported) of the instances in it: JavaScript
    /// forgets them when the space goes.
    links: Vec<u64>,
}

pub struct Wasm {
    engine: Engine,
    spaces: Vec<Option<Space>>,
    modules: Vec<Option<Module>>,
    /// Instances by handle, with the space they live in.
    instances: Vec<Option<(usize, wasmi::Instance)>>,
    /// Functions, memories, tables and globals JavaScript knows, by handle, with their space.
    externs: Vec<Option<(usize, Extern)>>,
    calls: HashMap<u64, (usize, Suspended)>,
    next_call: u64,
    /// Changes whenever a memory known to JavaScript moved or changed size.
    generation: u64,
    /// Where each memory's bytes were last time: memory handle -> (address, length).
    seen: HashMap<usize, (usize, usize)>,
    /// How many times each memory has moved or changed size: JavaScript keeps its buffer of a
    /// memory that did not (another instance's memory growing must not detach it).
    versions: HashMap<usize, u64>,
}

fn kind_of(ty: &ExternType) -> &'static str {
    match ty {
        ExternType::Func(_) => "function",
        ExternType::Memory(_) => "memory",
        ExternType::Table(_) => "table",
        ExternType::Global(_) => "global",
    }
}

fn type_name(ty: &ValType) -> &'static str {
    match ty {
        ValType::I32 => "i32",
        ValType::I64 => "i64",
        ValType::F32 => "f32",
        ValType::F64 => "f64",
        ValType::V128 => "v128",
        ValType::FuncRef => "funcref",
        ValType::ExternRef => "externref",
    }
}

fn type_list(types: &[ValType]) -> String {
    types.iter().map(type_name).collect::<Vec<_>>().join(",")
}

fn val_type(name: &str) -> Result<ValType, String> {
    Ok(match name {
        "i32" => ValType::I32,
        "i64" => ValType::I64,
        "f32" => ValType::F32,
        "f64" => ValType::F64,
        "externref" | "anyref" => ValType::ExternRef,
        "anyfunc" | "funcref" => ValType::FuncRef,
        other => return Err(format!("TypeError: unknown value type '{other}'")),
    })
}

/// A float as JavaScript would read it back exactly.
fn float_token(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f.is_infinite() {
        if f > 0.0 { "Infinity".into() } else { "-Infinity".into() }
    } else {
        format!("{f}")
    }
}

fn number(token: &str) -> f64 {
    match token {
        "Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        t => t.parse().unwrap_or(f64::NAN),
    }
}

/// JavaScript's ToInt32 on a number.
fn to_i32(n: f64) -> i32 {
    if !n.is_finite() { 0 } else { (n.trunc() % 4294967296.0) as i64 as i32 }
}

impl Wasm {
    pub fn new() -> Wasm {
        Wasm {
            engine: Engine::default(),
            spaces: Vec::new(),
            modules: Vec::new(),
            instances: Vec::new(),
            externs: Vec::new(),
            calls: HashMap::new(),
            next_call: 1,
            generation: 0,
            seen: HashMap::new(),
            versions: HashMap::new(),
        }
    }

    fn new_space(&mut self) -> usize {
        let limits = StoreLimitsBuilder::new().memory_size(MEMORY_LIMIT).build();
        let mut store = Store::new(&self.engine, limits);
        store.limiter(|limits| limits);
        self.spaces.push(Some(Space { store, live: 0, links: Vec::new() }));
        self.spaces.len() - 1
    }

    fn store(&self, space: usize) -> Result<&Store<StoreLimits>, String> {
        self.spaces.get(space).and_then(Option::as_ref).map(|s| &s.store).ok_or_else(|| "RuntimeError: gone".into())
    }

    fn store_mut(&mut self, space: usize) -> Result<&mut Store<StoreLimits>, String> {
        self.spaces
            .get_mut(space)
            .and_then(Option::as_mut)
            .map(|s| &mut s.store)
            .ok_or_else(|| "RuntimeError: gone".into())
    }

    fn handle(&mut self, space: usize, item: Extern) -> usize {
        if let Some(Some(s)) = self.spaces.get_mut(space) {
            s.live += 1;
        }
        self.externs.push(Some((space, item)));
        self.externs.len() - 1
    }

    fn extern_at(&self, handle: usize) -> Option<(usize, Extern)> {
        self.externs.get(handle).copied().flatten()
    }

    fn func(&self, handle: usize) -> Result<(usize, Func), String> {
        match self.extern_at(handle) {
            Some((s, Extern::Func(f))) => Ok((s, f)),
            _ => Err("TypeError: not a WebAssembly function".into()),
        }
    }

    fn memory(&self, handle: usize) -> Result<(usize, Memory), String> {
        match self.extern_at(handle) {
            Some((s, Extern::Memory(m))) => Ok((s, m)),
            _ => Err("TypeError: not a WebAssembly memory".into()),
        }
    }

    fn table_of(&self, handle: usize) -> Result<(usize, Table), String> {
        match self.extern_at(handle) {
            Some((s, Extern::Table(t))) => Ok((s, t)),
            _ => Err("TypeError: not a WebAssembly table".into()),
        }
    }

    fn global_of(&self, handle: usize) -> Result<(usize, Global), String> {
        match self.extern_at(handle) {
            Some((s, Extern::Global(g))) => Ok((s, g)),
            _ => Err("TypeError: not a WebAssembly global".into()),
        }
    }

    /// `WASM_FREE`: JavaScript let go of handle `handle` of kind `kind` (`e`: a function,
    /// memory, table or global; `i`: an instance; `m`: a module). A space nothing is held of any
    /// more is dropped, and with it all its memory; the links of its instances are returned (for
    /// JavaScript to forget the functions they import).
    pub fn free(&mut self, kind: &str, handle: usize) -> Vec<u64> {
        let space = match kind {
            "e" => self.externs.get_mut(handle).and_then(Option::take).map(|(space, item)| {
                if matches!(item, Extern::Memory(_)) {
                    self.seen.remove(&handle);
                    self.versions.remove(&handle);
                    crate::js::forget_external_buffer(handle as u64);
                }
                space
            }),
            "i" => self.instances.get_mut(handle).and_then(Option::take).map(|(space, _)| space),
            _ => {
                if let Some(m) = self.modules.get_mut(handle) {
                    *m = None;
                }
                None
            }
        };
        let Some(space) = space else { return Vec::new() };
        let calls_in_it = self.calls.values().any(|(s, _)| *s == space);
        if let Some(slot) = self.spaces.get_mut(space)
            && let Some(s) = slot
        {
            s.live = s.live.saturating_sub(1);
            if s.live == 0 && !calls_in_it {
                return slot.take().map(|s| s.links).unwrap_or_default();
            }
        }
        Vec::new()
    }

    /// A token from JavaScript as a value of type `ty`, for space `space`.
    fn value(&mut self, space: usize, token: &str, ty: &ValType) -> Result<Val, String> {
        Ok(match ty {
            ValType::I32 => Val::I32(token.parse::<i32>().unwrap_or_else(|_| to_i32(number(token)))),
            ValType::I64 => Val::I64(
                token
                    .strip_prefix('i')
                    .and_then(|t| t.parse().ok())
                    .ok_or("TypeError: an i64 must be given as a BigInt")?,
            ),
            ValType::F32 => Val::F32((number(token) as f32).into()),
            ValType::F64 => Val::F64(number(token).into()),
            ValType::ExternRef => match token.strip_prefix('x') {
                Some(n) => {
                    let n = n.parse::<u32>().unwrap_or(0);
                    Val::ExternRef(Nullable::Val(ExternRef::new(self.store_mut(space)?, n)))
                }
                None => Val::ExternRef(Nullable::Null),
            },
            ValType::FuncRef => match token.strip_prefix('f') {
                Some(n) => {
                    let (s, f) = self.func(n.parse().unwrap_or(usize::MAX))?;
                    if s != space {
                        return Err("TypeError: a function of another WebAssembly instance cannot go here".into());
                    }
                    Val::FuncRef(Nullable::Val(f))
                }
                None => Val::FuncRef(Nullable::Null),
            },
            ValType::V128 => return Err("TypeError: a v128 cannot come from JavaScript".into()),
        })
    }

    fn values(&mut self, space: usize, tokens: &str, types: &[ValType]) -> Result<Vec<Val>, String> {
        let mut parts = tokens.split('\t').filter(|t| !t.is_empty());
        types.iter().map(|ty| self.value(space, parts.next().unwrap_or("0"), ty)).collect()
    }

    /// A value from space `space` as a token for JavaScript.
    fn token(&mut self, space: usize, value: &Val) -> Result<String, String> {
        Ok(match value {
            Val::I32(v) => v.to_string(),
            Val::I64(v) => format!("i{v}"),
            Val::F32(v) => float_token(f64::from(v.to_float())),
            Val::F64(v) => float_token(v.to_float()),
            Val::ExternRef(Nullable::Val(r)) => {
                format!("x{}", r.data(self.store(space)?).downcast_ref::<u32>().copied().unwrap_or(0))
            }
            Val::FuncRef(Nullable::Val(f)) => {
                let f = *f;
                format!("f{}", self.handle(space, Extern::Func(f)))
            }
            Val::ExternRef(Nullable::Null) | Val::FuncRef(Nullable::Null) => "n".into(),
            Val::V128(_) => return Err("TypeError: a v128 cannot go to JavaScript".into()),
        })
    }

    fn tokens(&mut self, space: usize, values: &[Val]) -> Result<String, String> {
        let mut out = Vec::with_capacity(values.len());
        for value in values {
            out.push(self.token(space, value)?);
        }
        Ok(out.join("\t"))
    }

    /// `WASM_COMPILE`: bytes -> module handle.
    pub fn compile(&mut self, bytes: &[u8]) -> Result<usize, String> {
        let module = Module::new(&self.engine, bytes).map_err(|e| format!("CompileError: {e}"))?;
        self.modules.push(Some(module));
        Ok(self.modules.len() - 1)
    }

    /// Whether the bytes are a valid module.
    pub fn validate(&self, bytes: &[u8]) -> bool {
        Module::new(&self.engine, bytes).is_ok()
    }

    fn module(&self, module: usize) -> Result<&Module, String> {
        self.modules.get(module).and_then(Option::as_ref).ok_or_else(|| "TypeError: not a WebAssembly module".into())
    }

    /// `WASM_MODULE_INFO`: lines `i\tmodule\tname\tkind` for imports, `e\tname\tkind` for exports.
    pub fn module_info(&self, module: usize) -> Result<String, String> {
        let module = self.module(module)?;
        let mut lines: Vec<String> =
            module.imports().map(|i| format!("i\t{}\t{}\t{}", i.module(), i.name(), kind_of(i.ty()))).collect();
        lines.extend(module.exports().map(|e| format!("e\t{}\t{}", e.name(), kind_of(e.ty()))));
        Ok(lines.join("\n"))
    }

    /// `WASM_INSTANTIATE`: one entry per import, in order: `f` (a JavaScript function, the
    /// `index`-th of link `link`), `h<handle>` (something wasm already), `g<token>` (a number for
    /// a global). Returns the instance handle. The instance lives in the space of what it imports
    /// from wasm, or in a space of its own.
    pub fn instantiate(&mut self, module: usize, link: u64, spec: &str) -> Result<usize, String> {
        let module = self.module(module)?.clone();
        let entries: Vec<&str> = if spec.is_empty() { Vec::new() } else { spec.split('\t').collect() };
        let imports: Vec<(String, String, ExternType)> =
            module.imports().map(|i| (i.module().to_owned(), i.name().to_owned(), i.ty().clone())).collect();
        if entries.len() != imports.len() {
            return Err("LinkError: imports don't match the module".into());
        }
        let mut space = None;
        for entry in &entries {
            if let Some(h) = entry.strip_prefix('h') {
                let (s, _) = self.extern_at(h.parse().unwrap_or(usize::MAX)).ok_or("LinkError: unknown import")?;
                if space.is_some_and(|other| other != s) {
                    return Err("LinkError: imports from separate WebAssembly instances cannot be combined here".into());
                }
                space = Some(s);
            }
        }
        let made = space.is_none();
        let space = match space {
            Some(s) => s,
            None => self.new_space(),
        };
        let result = self.link_and_start(space, &module, link, &imports, &entries);
        match result {
            Ok(instance) => {
                if let Some(Some(s)) = self.spaces.get_mut(space) {
                    s.live += 1;
                    s.links.push(link);
                }
                self.instances.push(Some((space, instance)));
                self.sync_memories();
                Ok(self.instances.len() - 1)
            }
            Err(e) => {
                if made {
                    self.spaces[space] = None;
                }
                Err(e)
            }
        }
    }

    fn link_and_start(
        &mut self,
        space: usize,
        module: &Module,
        link: u64,
        imports: &[(String, String, ExternType)],
        entries: &[&str],
    ) -> Result<wasmi::Instance, String> {
        let mut linker = Linker::<StoreLimits>::new(&self.engine);
        for (index, ((space_name, name, ty), entry)) in imports.iter().zip(entries).enumerate() {
            let item = match (*entry, ty) {
                ("f", ExternType::Func(func_type)) => {
                    let func_type: FuncType = func_type.clone();
                    Extern::Func(Func::new(self.store_mut(space)?, func_type, move |_, params, _| {
                        Err(wasmi::Error::host(ImportCall { link, index, args: params.to_vec() }))
                    }))
                }
                (h, _) if h.starts_with('h') => {
                    let (_, item) = self
                        .extern_at(h[1..].parse::<usize>().unwrap_or(usize::MAX))
                        .ok_or("LinkError: unknown import")?;
                    if !matches!(
                        (&item, ty),
                        (Extern::Func(_), ExternType::Func(_))
                            | (Extern::Memory(_), ExternType::Memory(_))
                            | (Extern::Table(_), ExternType::Table(_))
                            | (Extern::Global(_), ExternType::Global(_))
                    ) {
                        return Err(format!("LinkError: import {space_name}.{name} must be a {}", kind_of(ty)));
                    }
                    item
                }
                (g, ExternType::Global(global_type)) if g.starts_with('g') => {
                    let value = self.value(space, &g[1..], &global_type.content())?;
                    Extern::Global(Global::new(self.store_mut(space)?, value, Mutability::Const))
                }
                _ => return Err(format!("LinkError: import {space_name}.{name} must be a {}", kind_of(ty))),
            };
            linker.define(space_name, name, item).map_err(|e| format!("LinkError: {e}"))?;
        }
        linker.instantiate_and_start(self.store_mut(space)?, module).map_err(|e| format!("LinkError: {e}"))
    }

    /// `WASM_EXPORTS`: lines `name\tkind\thandle`.
    pub fn exports(&mut self, instance: usize) -> Result<String, String> {
        let (space, instance) =
            self.instances.get(instance).copied().flatten().ok_or("TypeError: not a WebAssembly instance")?;
        let found: Vec<(String, Extern)> =
            instance.exports(self.store(space)?).map(|e| (e.name().to_owned(), e.into_extern())).collect();
        let mut lines = Vec::new();
        for (name, item) in found {
            let kind = match item {
                Extern::Func(_) => "function",
                Extern::Memory(_) => "memory",
                Extern::Table(_) => "table",
                Extern::Global(_) => "global",
            };
            let handle = self.handle(space, item);
            lines.push(format!("{name}\t{kind}\t{handle}"));
        }
        self.sync_memories();
        Ok(lines.join("\n"))
    }

    /// `WASM_FUNC_TYPE`: `params\tresults`, each a comma-separated list of type names.
    pub fn func_type(&self, handle: usize) -> Result<String, String> {
        let (space, func) = self.func(handle)?;
        let ty = func.ty(self.store(space)?);
        Ok(format!("{}\t{}", type_list(ty.params()), type_list(ty.results())))
    }

    /// `WASM_CALL`: calls function `handle` with arguments as tokens; a step.
    pub fn call(&mut self, handle: usize, args: &str) -> Result<String, String> {
        let (space, func) = self.func(handle)?;
        let ty = func.ty(self.store(space)?);
        let inputs = self.values(space, args, ty.params())?;
        let results = ty.results().to_vec();
        let mut outputs: Vec<Val> = results.iter().map(|t| Val::default_for_ty(*t)).collect();
        let step = func.call_resumable(self.store_mut(space)?, &inputs, &mut outputs);
        self.after(space, step, results, outputs)
    }

    /// `WASM_RESUME`: the import a suspended call was waiting for returned these; a step.
    pub fn resume(&mut self, call: u64, returned: &str) -> Result<String, String> {
        let (space, Suspended { call, results }) = self.calls.remove(&call).ok_or("RuntimeError: that call is over")?;
        let ty = call.host_func().ty(self.store(space)?);
        let inputs = self.values(space, returned, ty.results())?;
        let mut outputs: Vec<Val> = results.iter().map(|t| Val::default_for_ty(*t)).collect();
        let step = call.resume(self.store_mut(space)?, &inputs, &mut outputs);
        self.after(space, step, results, outputs)
    }

    /// `WASM_ABORT`: the import threw; the suspended call is given up.
    pub fn abort(&mut self, call: u64) {
        self.calls.remove(&call);
    }

    fn after(
        &mut self,
        space: usize,
        step: Result<ResumableCall, wasmi::Error>,
        results: Vec<ValType>,
        outputs: Vec<Val>,
    ) -> Result<String, String> {
        self.sync_memories();
        let step = match step {
            Ok(step) => step,
            // The function called was itself an import (a module can export what it imports):
            // there is no wasm to come back to, so the import is all there is to do. Call 0
            // says so.
            Err(e) if e.downcast_ref::<ImportCall>().is_some() => {
                let import = e.downcast_ref::<ImportCall>().expect("checked just above");
                let (link, index, args) = (import.link, import.index, import.args.clone());
                let args = self.tokens(space, &args)?;
                return Ok(format!("c\t{}\t0\t{link}\t{index}\t{}\t{args}", self.generation, type_list(&results)));
            }
            Err(e) => return Err(format!("RuntimeError: {e}")),
        };
        match step {
            ResumableCall::Finished => {
                let results = self.tokens(space, &outputs)?;
                Ok(format!("r\t{}\t{results}", self.generation))
            }
            ResumableCall::HostTrap(call) => {
                let Some(import) = call.host_error().downcast_ref::<ImportCall>() else {
                    return Err(format!("RuntimeError: {}", call.host_error()));
                };
                let (link, index, args) = (import.link, import.index, import.args.clone());
                let returns = type_list(call.host_func().ty(self.store(space)?).results());
                let args = self.tokens(space, &args)?;
                let id = self.next_call;
                self.next_call += 1;
                self.calls.insert(id, (space, Suspended { call, results }));
                Ok(format!("c\t{}\t{id}\t{link}\t{index}\t{returns}\t{args}", self.generation))
            }
            ResumableCall::OutOfFuel(_) => Err("RuntimeError: out of fuel".into()),
        }
    }

    /// Tells JavaScript's engine where each memory's bytes are now, noting any that moved.
    fn sync_memories(&mut self) {
        for (handle, item) in self.externs.iter().enumerate() {
            let Some((space, Extern::Memory(memory))) = item else { continue };
            let Some(Some(space)) = self.spaces.get(*space) else { continue };
            let now = (memory.data_ptr(&space.store) as usize, memory.data_size(&space.store));
            if self.seen.get(&handle) != Some(&now) {
                self.seen.insert(handle, now);
                crate::js::set_external_buffer(handle as u64, now.0 as *mut u8, now.1);
                self.generation += 1;
                *self.versions.entry(handle).or_default() += 1;
            }
        }
    }

    /// `WASM_MEMORY_NEW`: a memory of `initial` pages, at most `maximum` (negative: no limit).
    pub fn memory_new(&mut self, initial: f64, maximum: f64) -> Result<usize, String> {
        let ty = MemoryType::new(initial as u32, (maximum >= 0.0).then_some(maximum as u32));
        let space = self.new_space();
        let memory = Memory::new(self.store_mut(space)?, ty).map_err(|e| format!("RangeError: {e}"))?;
        let handle = self.handle(space, Extern::Memory(memory));
        self.sync_memories();
        Ok(handle)
    }

    /// `WASM_MEMORY_GROW`: `old pages\tgeneration`.
    pub fn memory_grow(&mut self, handle: usize, delta: f64) -> Result<String, String> {
        let (space, memory) = self.memory(handle)?;
        let old = memory.grow(self.store_mut(space)?, delta as u64).map_err(|e| format!("RangeError: {e}"))?;
        self.sync_memories();
        Ok(format!("{old}\t{}", self.generation))
    }

    /// `WASM_MEMORY_SYNC`: `generation\tthis memory's version`, after making sure memory `handle`
    /// is known to JavaScript's engine.
    pub fn memory_sync(&mut self, handle: usize) -> Result<String, String> {
        self.memory(handle)?;
        self.sync_memories();
        Ok(format!("{}\t{}", self.generation, self.versions.get(&handle).copied().unwrap_or(0)))
    }

    /// `WASM_TABLE_NEW`
    pub fn table_new(&mut self, element: &str, initial: f64, maximum: f64, init: &str) -> Result<usize, String> {
        let ty = val_type(element)?;
        let element = if ty == ValType::FuncRef { RefType::Func } else { RefType::Extern };
        // A table that starts out holding a function lives with that function.
        let space = match init.strip_prefix('f') {
            Some(h) => self.func(h.parse().unwrap_or(usize::MAX))?.0,
            None => self.new_space(),
        };
        let init = self.reference(space, init, &ty)?;
        let table = Table::new(
            self.store_mut(space)?,
            TableType::new(element, initial as u32, (maximum >= 0.0).then_some(maximum as u32)),
            init,
        )
        .map_err(|e| format!("RangeError: {e}"))?;
        Ok(self.handle(space, Extern::Table(table)))
    }

    fn reference(&mut self, space: usize, token: &str, ty: &ValType) -> Result<Ref, String> {
        Ok(match self.value(space, token, ty)? {
            Val::FuncRef(f) => Ref::Func(f),
            Val::ExternRef(r) => Ref::Extern(r),
            _ => return Err("TypeError: a table holds references".into()),
        })
    }

    /// `WASM_TABLE`: `size`, `type`, `get` (index), `set` (index, token), `grow` (delta, token).
    pub fn table(&mut self, handle: usize, action: &str, index: f64, token: &str) -> Result<String, String> {
        let (space, table) = self.table_of(handle)?;
        let ty = match table.ty(self.store(space)?).element() {
            RefType::Func => ValType::FuncRef,
            RefType::Extern => ValType::ExternRef,
        };
        Ok(match action {
            "size" => table.size(self.store(space)?).to_string(),
            "type" => type_name(&ty).into(),
            "get" => {
                let item = table.get(self.store(space)?, index as u64).ok_or("RangeError: index out of bounds")?;
                let value = match item {
                    Ref::Func(f) => Val::FuncRef(f),
                    Ref::Extern(r) => Val::ExternRef(r),
                };
                self.token(space, &value)?
            }
            "set" => {
                let value = self.reference(space, token, &ty)?;
                table.set(self.store_mut(space)?, index as u64, value).map_err(|e| format!("RangeError: {e}"))?;
                String::new()
            }
            "grow" => {
                let value = self.reference(space, token, &ty)?;
                table
                    .grow(self.store_mut(space)?, index as u64, value)
                    .map_err(|e| format!("RangeError: {e}"))?
                    .to_string()
            }
            _ => return Err("TypeError: unknown table action".into()),
        })
    }

    /// `WASM_GLOBAL_NEW`
    pub fn global_new(&mut self, ty: &str, mutable: bool, token: &str) -> Result<usize, String> {
        let space = match token.strip_prefix('f') {
            Some(h) => self.func(h.parse().unwrap_or(usize::MAX))?.0,
            None => self.new_space(),
        };
        let value = self.value(space, token, &val_type(ty)?)?;
        let global =
            Global::new(self.store_mut(space)?, value, if mutable { Mutability::Var } else { Mutability::Const });
        Ok(self.handle(space, Extern::Global(global)))
    }

    /// `WASM_GLOBAL`: `get`, `set` (token), `type` (`type\tmutable`).
    pub fn global(&mut self, handle: usize, action: &str, token: &str) -> Result<String, String> {
        let (space, global) = self.global_of(handle)?;
        let ty = global.ty(self.store(space)?);
        Ok(match action {
            "get" => {
                let value = global.get(self.store(space)?);
                self.token(space, &value)?
            }
            "set" => {
                let value = self.value(space, token, &ty.content())?;
                global.set(self.store_mut(space)?, value).map_err(|e| format!("TypeError: {e}"))?;
                String::new()
            }
            "type" => format!("{}\t{}", type_name(&ty.content()), ty.mutability() == Mutability::Var),
            _ => return Err("TypeError: unknown global action".into()),
        })
    }
}

/// The `WASM_*` host calls, for a page or a worker: `wasm` is that world's modules and instances
/// (made on first use).
pub fn host_call(wasm: &mut Option<Box<Wasm>>, op: u32, args: &[crate::js::Value]) -> Result<crate::js::Value, String> {
    use crate::js::{Value, op};
    let wasm = wasm.get_or_insert_with(|| Box::new(Wasm::new()));
    let text = |i: usize| args.get(i).and_then(Value::str).unwrap_or("");
    let int = |i: usize| args.get(i).and_then(Value::num).unwrap_or(0.0);
    let handle = |i: usize| int(i) as usize;
    let bytes = |i: usize| -> Vec<u8> { text(i).chars().map(|c| c as u32 as u8).collect() };
    Ok(match op {
        op::WASM_COMPILE => Value::Num(wasm.compile(&bytes(0))? as f64),
        op::WASM_VALIDATE => Value::Bool(wasm.validate(&bytes(0))),
        op::WASM_MODULE_INFO => Value::Str(wasm.module_info(handle(0))?),
        op::WASM_INSTANTIATE => Value::Num(wasm.instantiate(handle(0), int(1) as u64, text(2))? as f64),
        op::WASM_EXPORTS => Value::Str(wasm.exports(handle(0))?),
        op::WASM_CALL => Value::Str(wasm.call(handle(0), text(1))?),
        op::WASM_RESUME => Value::Str(wasm.resume(int(0) as u64, text(1))?),
        op::WASM_ABORT => {
            wasm.abort(int(0) as u64);
            Value::Undefined
        }
        op::WASM_FUNC_TYPE => Value::Str(wasm.func_type(handle(0))?),
        op::WASM_MEMORY_NEW => Value::Num(wasm.memory_new(int(0), int(1))? as f64),
        op::WASM_MEMORY_GROW => Value::Str(wasm.memory_grow(handle(0), int(1))?),
        op::WASM_MEMORY_SYNC => Value::Str(wasm.memory_sync(handle(0))?),
        op::WASM_TABLE_NEW => Value::Num(wasm.table_new(text(0), int(1), int(2), text(3))? as f64),
        op::WASM_TABLE => Value::Str(wasm.table(handle(0), text(1), int(2), text(3))?),
        op::WASM_GLOBAL_NEW => {
            Value::Num(wasm.global_new(text(0), args.get(1).is_some_and(Value::truthy), text(2))? as f64)
        }
        op::WASM_FREE => {
            Value::Str(wasm.free(text(0), handle(1)).iter().map(u64::to_string).collect::<Vec<_>>().join(","))
        }
        _ => Value::Str(wasm.global(handle(0), text(1), text(2))?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // (module (memory (export "mem") 1) (func (export "f") (result i32) i32.const 7))
    const MODULE: &[u8] = &[
        0, 97, 115, 109, 1, 0, 0, 0, 1, 5, 1, 96, 0, 1, 127, 3, 2, 1, 0, 5, 3, 1, 0, 1, 7, 11, 2, 3, 109, 101, 109, 2,
        0, 1, 102, 0, 0, 10, 6, 1, 4, 0, 65, 7, 11,
    ];

    #[test]
    fn an_instance_is_dropped_once_nothing_of_it_is_held() {
        let mut wasm = Wasm::new();
        let module = wasm.compile(MODULE).unwrap();
        let live_spaces = |w: &Wasm| w.spaces.iter().filter(|s| s.is_some()).count();
        let mut instances = Vec::new();
        for _ in 0..3 {
            let instance = wasm.instantiate(module, 1, "").unwrap();
            let handles: Vec<usize> = wasm
                .exports(instance)
                .unwrap()
                .lines()
                .map(|l| l.rsplit('\t').next().unwrap().parse().unwrap())
                .collect();
            instances.push((instance, handles));
        }
        assert_eq!(live_spaces(&wasm), 3, "each instance has a space of its own");
        let (instance, handles) = instances.remove(0);
        // An export still held keeps the instance (and its memory) alive.
        wasm.free("i", instance);
        assert_eq!(live_spaces(&wasm), 3);
        let f = handles.iter().copied().find(|&h| wasm.func(h).is_ok()).unwrap();
        assert_eq!(wasm.call(f, "").unwrap(), format!("r\t{}\t7", wasm.generation));
        for h in handles {
            wasm.free("e", h);
        }
        assert_eq!(live_spaces(&wasm), 2, "once nothing is held, the space goes");
        assert!(wasm.call(f, "").is_err(), "and what was in it with it");
    }
}
