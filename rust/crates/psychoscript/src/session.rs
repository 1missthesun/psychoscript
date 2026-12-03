//! A session: a run whose top level returns functions, kept to call them again and again, and saved between calls as
//! any run is. And the zero-copy host functions, [`HostFunction::direct`](crate::HostFunction::direct), which work on
//! the program's own values through a [`HostCtx`].

use std::borrow::Cow;
use std::marker::PhantomData;
use std::sync::Arc;

use crate::accessors::Read;
use crate::object::Kind;
use crate::program::Program;
use crate::value::Value;
use crate::vm::Vm;
use crate::{
    Code, CompiledModule, Data, Outcome, ProgramOptions, Runtime, Snapshot, SnapshotError,
    SuspendError,
};

/// What a session's run keeps: the value its top level returned, once it has.
#[derive(Default)]
pub(crate) struct SessionState {
    pub exports: Option<Value>,
}

/// A run kept to call the functions its top level returned ([`Runtime::session`]). Each call runs as a run does, with
/// the run's limits counting from the call, its async host calls driven to their end, and its value crossing back as
/// a run's result does; what the program keeps (its variables, its objects) stays from call to call. A failure that
/// ends a run (a limit, an interruption) leaves the session failed: every later call fails with it. Between calls it
/// saves as a suspended run does ([`Session::save`]), to continue in another process built from the same version.
pub struct Session {
    program: Program,
}

impl Session {
    pub(crate) fn start(rt: &Runtime, code: Code<'_>, options: &ProgramOptions) -> (Self, Outcome) {
        let mut program = Program::session(rt, code, options);
        let outcome = program.drive_session(|_| {});
        if let (Err(failed), Some(vm)) = (&outcome.result, program.session_vm()) {
            vm.fatal
                .get_or_insert_with(|| (failed.kind.clone(), failed.message.to_run_text()));
        }
        (Self { program }, outcome)
    }

    pub(crate) fn restore(rt: &Runtime, state: &Snapshot) -> Result<Self, SnapshotError> {
        Program::restore_session(rt, state).map(|program| Self { program })
    }

    /// Calls the function the top level returned as `name`, with `args` as its arguments and what the top level
    /// returned as `this`, and runs until its value, awaited if a promise, has crossed back: its outcome, with what the
    /// run logged since the last outcome. Jobs and host calls the call leaves pending go on in later calls.
    pub fn call(&mut self, name: &str, args: &[Data]) -> Outcome {
        self.program.drive_session(|vm| call(vm, name, args))
    }

    /// Merges a precompiled [`CompiledModule`] into this session and executes it through the session
    /// driver without re-compiling. Loaded modules survive [`Session::save`] and
    /// [`Runtime::restore_session`].
    ///
    /// Each call appends and executes the module's bytecode, so embedder module loaders should
    /// cache module exports per specifier rather than repeatedly re-evaluating the same module.
    pub fn eval_compiled(&mut self, module: &CompiledModule) -> Outcome {
        self.program
            .drive_session(|vm| eval_compiled_in_session(vm, module))
    }

    /// Compiles `source` as a synchronous named module (respecting
    /// [`Limits::max_source_bytes`](crate::Limits::max_source_bytes)) and executes it in this
    /// session.
    pub fn eval_module(&mut self, source: &str, name: &str) -> Outcome {
        let Some(vm) = self.program.session_vm() else {
            return self.program.drive_session(|_| {});
        };
        if vm.fatal.is_some() {
            return self.program.drive_session(|_| {});
        }
        let limit = vm.limits.source_limit();
        let metadata = vm.host.run.metadata();
        match crate::run::compile_module(source, name, limit) {
            Ok(compiled) => self.eval_compiled(&compiled),
            Err(diag) => Outcome {
                result: Err(diag),
                warnings: Vec::new(),
                logs: Vec::new(),
                truncated: false,
                metadata,
            },
        }
    }

    /// The session's state as of its last call, which [`Runtime::restore_session`] continues. Fails while a host call
    /// that can't be saved is in flight (as [`Suspender::suspend`](crate::Suspender::suspend) does), or once the
    /// session failed. The session goes on either way.
    pub fn save(&self) -> Result<Snapshot, SuspendError> {
        self.program.save_session()
    }
}

/// Sets up the call: a frame that calls the function and settles a promise with how it ended (as `Promise.try`
/// does), whose value crosses back as a program's result does.
fn call(vm: &mut Vm, name: &str, args: &[Data]) {
    let exports = vm
        .session
        .as_ref()
        .and_then(|s| s.exports)
        .unwrap_or(Value::Undef);
    let key = vm
        .atoms
        .intern(&crate::strings::external_text(name.to_owned()));
    let read = match exports {
        Value::Obj(_) => vm.op_read(&exports, key),
        _ => Ok(Read::Value(Value::Undef)),
    };
    let target = match read {
        Ok(Read::Value(f)) if vm.is_callable(&f) => Ok(f),
        Ok(Read::Value(_)) => {
            let message = format!("The session has no function {name}.");
            let e = vm.type_error(&message);
            vm.outcome.get_or_insert(Err(e));
            return;
        }
        Ok(Read::Getter(g)) => Err(g),
        Err(e) => {
            vm.outcome.get_or_insert(Err(e));
            return;
        }
    };
    let mut vals = Vec::with_capacity(args.len());
    for a in args {
        match crate::convert::from_data_bounded(vm, a) {
            Ok(v) => vals.push(v),
            Err(e) => {
                vm.outcome.get_or_insert(Err(e));
                return;
            }
        }
    }
    let p = vm.new_promise();
    if crate::cross::program_result(vm, Value::Obj(p)).is_err() {
        return;
    }
    let (u, z) = (Value::Undef, Value::Num(0.0));
    let entered = match target {
        Ok(f) => crate::promise::enter_settle(
            vm,
            u,
            crate::promise::TRY,
            Value::Obj(p),
            u,
            z,
            f,
            exports,
            &vals,
        ),
        Err(g) => {
            let name_val = vm.atom_val(key);
            crate::promise::enter_settle(
                vm,
                u,
                crate::promise::SESSION_GET,
                Value::Obj(p),
                name_val,
                z,
                g,
                exports,
                &vals,
            )
        }
    };
    match entered {
        Ok(_) => vm.take_entered(),
        Err(e) => vm.reject(p, e),
    }
}

/// Loads a precompiled module and drives its synchronous entry closure through `Promise.try`,
/// matching `call` so results, promises, limits, GC, and error stacks behave identically.
fn eval_compiled_in_session(vm: &mut Vm, module: &CompiledModule) {
    let entry_idx = match vm.load_module(module) {
        Ok(idx) => idx,
        Err(e) => {
            vm.outcome.get_or_insert(Err(e));
            return;
        }
    };
    let entry = make_module_entry(vm, entry_idx);
    let p = vm.new_promise();
    if crate::cross::program_result(vm, Value::Obj(p)).is_err() {
        return;
    }
    let (u, z) = (Value::Undef, Value::Num(0.0));
    let entered = crate::promise::enter_settle(
        vm,
        u,
        crate::promise::TRY,
        Value::Obj(p),
        u,
        z,
        entry,
        Value::Undef,
        &[],
    );
    match entered {
        Ok(_) => vm.take_entered(),
        Err(e) => vm.reject(p, e),
    }
}

fn make_module_entry(vm: &mut Vm, entry_idx: usize) -> Value {
    let proto = vm.protos[entry_idx].clone();
    let fp = vm.realm.function_proto;
    Value::Obj(vm.alloc(crate::object::Obj::new(
        Some(fp),
        Kind::Closure(Box::new(crate::object::Closure {
            proto,
            upvals: Arc::from(Vec::new()),
            this: Value::Undef,
            home: Value::Undef,
            fields: Value::Undef,
        })),
    )))
}

// ---------- direct host functions ----------

/// A program value a [`HostFunction::direct`](crate::HostFunction::direct) call can use while it runs, and only then:
/// nothing collects the run's heap during a host call, and a `Val` can't outlive the call it was given to.
///
/// ```
/// use psychoscript::{HostFunction, Val};
/// let first = HostFunction::direct(|ctx, args| ctx.get_index(args.get(0), 0));
/// ```
///
/// ```compile_fail
/// use psychoscript::{HostFunction, Val};
/// static KEPT: std::sync::Mutex<Option<Val<'static>>> = std::sync::Mutex::new(None);
/// let keeps = HostFunction::direct(|_, args| {
///     *KEPT.lock().unwrap() = Some(args.get(0));
///     Ok(Val::undefined())
/// });
/// ```
#[derive(Clone, Copy, Debug)]
pub struct Val<'a> {
    pub(crate) v: Value,
    /// Invariant in `'a`, so a value of one call can't be kept for another.
    scope: PhantomData<fn(&'a ()) -> &'a ()>,
}

impl<'a> Val<'a> {
    pub(crate) fn of(v: Value) -> Self {
        Val {
            v: match v {
                Value::Uninit => Value::Undef,
                v => v,
            },
            scope: PhantomData,
        }
    }

    pub fn undefined() -> Self {
        Self::of(Value::Undef)
    }

    pub fn null() -> Self {
        Self::of(Value::Null)
    }

    pub fn bool(b: bool) -> Self {
        Self::of(Value::Bool(b))
    }

    pub fn num(n: f64) -> Self {
        Self::of(Value::Num(n))
    }

    pub fn is_undefined(self) -> bool {
        matches!(self.v, Value::Undef)
    }

    pub fn is_null(self) -> bool {
        matches!(self.v, Value::Null)
    }

    pub fn as_bool(self) -> Option<bool> {
        match self.v {
            Value::Bool(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_f64(self) -> Option<f64> {
        match self.v {
            Value::Num(n) => Some(n),
            _ => None,
        }
    }
}

/// The receiver and arguments of a direct host function's call.
#[derive(Clone, Copy)]
pub struct Args<'a> {
    this: Value,
    args: &'a [Value],
}

impl<'a> Args<'a> {
    pub fn this(&self) -> Val<'a> {
        Val::of(self.this)
    }

    pub fn len(&self) -> usize {
        self.args.len()
    }

    pub fn is_empty(&self) -> bool {
        self.args.is_empty()
    }

    /// The argument at `index`; undefined past the last.
    pub fn get(&self, index: usize) -> Val<'a> {
        Val::of(self.args.get(index).copied().unwrap_or(Value::Undef))
    }
}

/// The run a direct host function's call is in: it reads and makes the program's values in place, as the program's
/// own code would.
pub struct HostCtx<'a> {
    vm: &'a mut Vm,
    /// Where the host's time in the call started; the program's time in a call the host makes is the program's.
    span: Option<crate::time::Instant>,
}

pub(crate) type DirectFn =
    dyn for<'a> Fn(&mut HostCtx<'a>, Args<'a>) -> Result<Val<'a>, Val<'a>> + Send + Sync;

/// Calls a direct host function as a synchronous one is called (`host::call_host`): it is the run's synchronous call
/// in progress, and the host's time is not the program's.
pub(crate) fn call_direct(
    vm: &mut Vm,
    f: Arc<DirectFn>,
    this: Value,
    args: &[Value],
    label: &str,
) -> crate::vm::Res {
    let call = vm.host.next_call();
    vm.host.enter_sync(call, label.to_owned());
    let span = vm.host_span();
    let mut ctx = HostCtx { vm, span };
    let r = f(&mut ctx, Args { this, args });
    let HostCtx { vm, span } = ctx;
    vm.end_host_span(span);
    vm.host.leave_sync();
    r.map(|v| v.v).map_err(|e| e.v)
}

impl<'a> HostCtx<'a> {
    fn key(&mut self, name: &str) -> crate::strings::Atom {
        match crate::strings::has_mark(name) {
            false => self.vm.atoms.intern(name),
            true => self
                .vm
                .atoms
                .intern(&crate::strings::external_text(name.to_owned())),
        }
    }

    /// `typeof v`.
    pub fn type_of(&self, v: Val<'a>) -> &'static str {
        self.vm.type_of(&v.v)
    }

    pub fn is_array(&self, v: Val<'a>) -> bool {
        matches!(v.v, Value::Obj(id) if matches!(self.vm.heap[id as usize].kind, Kind::Array(_)))
    }

    /// A string's text, borrowed from the run; an unpaired surrogate reads as U+FFFD.
    pub fn text(&self, v: Val<'a>) -> Option<Cow<'_, str>> {
        match v.v {
            Value::Str(s) => Some(crate::strings::host_text(self.vm.text(s))),
            _ => None,
        }
    }

    /// The bytes of a typed array, an `ArrayBuffer` or a `DataView`, in place.
    pub fn bytes(&self, v: Val<'a>) -> Option<&[u8]> {
        match v.v {
            Value::Obj(id) => match &self.vm.heap[id as usize].kind {
                Kind::Bytes(b) => Some(b.data(self.vm)),
                _ => None,
            },
            _ => None,
        }
    }

    /// [`HostCtx::bytes`], to write.
    pub fn bytes_mut(&mut self, v: Val<'a>) -> Option<&mut [u8]> {
        match v.v {
            Value::Obj(id) => match &self.vm.heap[id as usize].kind {
                Kind::Bytes(b) => {
                    let b = **b;
                    Some(b.data_mut(self.vm))
                }
                _ => None,
            },
            _ => None,
        }
    }

    pub fn string(&mut self, s: &str) -> Val<'a> {
        Val::of(match crate::strings::has_mark(s) {
            false => self.vm.string_of_str(s),
            true => self
                .vm
                .string_val(crate::strings::external_text(s.to_owned())),
        })
    }

    /// A new empty object.
    pub fn object(&mut self) -> Val<'a> {
        Val::of(Value::Obj(self.vm.new_object()))
    }

    /// A new array of `items`.
    pub fn array(&mut self, items: &[Val<'a>]) -> Val<'a> {
        Val::of(self.vm.new_array(items.iter().map(|v| v.v).collect()))
    }

    /// `o[name]`, as the program reads it: a getter runs, and a failure is what it throws.
    pub fn get(&mut self, o: Val<'a>, name: &str) -> Result<Val<'a>, Val<'a>> {
        let key = self.key(name);
        let read = self.vm.op_read(&o.v, key).map_err(Val::of)?;
        self.read(o, read)
    }

    /// `o[name] = v`, as the program writes it: a setter runs, a frozen object or a read-only property refuses it.
    pub fn set(&mut self, o: Val<'a>, name: &str, v: Val<'a>) -> Result<(), Val<'a>> {
        let key = self.key(name);
        self.vm
            .check_assignment_at(&o.v, key, &v.v)
            .map_err(Val::of)?;
        let setter = self.vm.op_write(&o.v, key, v.v).map_err(Val::of)?;
        self.write(o, setter, v)
    }

    /// `o[index]`, as [`HostCtx::get`].
    pub fn get_index(&mut self, o: Val<'a>, index: u32) -> Result<Val<'a>, Val<'a>> {
        let key = Value::Num(index as f64);
        let read = self.vm.op_read_elem(&o.v, &key).map_err(Val::of)?;
        self.read(o, read)
    }

    /// `o[index] = v`, as [`HostCtx::set`]: a typed array converts and stores the number, an array grows.
    pub fn set_index(&mut self, o: Val<'a>, index: u32, v: Val<'a>) -> Result<(), Val<'a>> {
        let key = Value::Num(index as f64);
        self.vm.check_assignment(&o.v, &v.v).map_err(Val::of)?;
        let setter = self.vm.op_write_elem(&o.v, &key, v.v).map_err(Val::of)?;
        self.write(o, setter, v)
    }

    fn read(&mut self, o: Val<'a>, read: Read) -> Result<Val<'a>, Val<'a>> {
        match read {
            Read::Value(v) => Ok(Val::of(v)),
            Read::Getter(g) => self.call(Val::of(g), o, &[]),
        }
    }

    fn write(&mut self, o: Val<'a>, setter: Option<Value>, v: Val<'a>) -> Result<(), Val<'a>> {
        match setter {
            Some(s) => self.call(Val::of(s), o, &[v]).map(|_| ()),
            None => Ok(()),
        }
    }

    /// `Object.keys(o)`: its own enumerable string keys, in order.
    pub fn keys(&mut self, o: Val<'a>) -> Vec<Val<'a>> {
        let Value::Obj(id) = o.v else {
            return Vec::new();
        };
        let keys = self.vm.own_keys(id);
        keys.into_iter()
            .map(|k| Val::of(self.vm.atom_val(k)))
            .collect()
    }

    /// Calls a program function, as the program would call it. The time it takes is the program's.
    pub fn call(
        &mut self,
        f: Val<'a>,
        this: Val<'a>,
        args: &[Val<'a>],
    ) -> Result<Val<'a>, Val<'a>> {
        let args: Vec<Value> = args.iter().map(|v| v.v).collect();
        self.vm.end_host_span(self.span.take());
        let r = self.vm.call(&f.v, this.v, &args);
        self.span = self.vm.host_span();
        r.map(Val::of).map_err(Val::of)
    }

    /// Merges a precompiled [`CompiledModule`] into this live VM and executes it synchronously
    /// without re-compiling (ideal for host-implemented `require()` loaders). The time the module
    /// executes is counted as program time. Loaded modules survive snapshots and session save/restore.
    ///
    /// Each call appends and executes the module's bytecode, so embedder module loaders should
    /// cache module exports per specifier rather than repeatedly re-evaluating the same module.
    pub fn eval_compiled(&mut self, module: &CompiledModule) -> Result<Val<'a>, Val<'a>> {
        if self.vm.fatal.is_some() {
            return Err(Val::undefined());
        }
        let entry_idx = self.vm.load_module(module).map_err(Val::of)?;
        let entry = make_module_entry(self.vm, entry_idx);
        self.call(Val::of(entry), Val::undefined(), &[])
    }

    /// Compiles `source` as a synchronous named module (respecting
    /// [`Limits::max_source_bytes`](crate::Limits::max_source_bytes)) and executes it in this live
    /// VM.
    pub fn eval_module(&mut self, source: &str, name: &str) -> Result<Val<'a>, Val<'a>> {
        if self.vm.fatal.is_some() {
            return Err(Val::undefined());
        }
        let limit = self.vm.limits.source_limit();
        let budget = self.vm.stack_remaining();
        let compiled = crate::run::compile_module_with_budget(source, name, limit, budget);
        let compiled = match compiled {
            Ok(c) => c,
            Err(e) => {
                let msg = e
                    .message
                    .strip_prefix("SyntaxError: ")
                    .unwrap_or(&e.message);
                let err = match e.kind {
                    crate::DiagnosticKind::ParseError => self.vm.syntax_error(msg),
                    _ => {
                        let proto = self.vm.realm.error_proto;
                        self.vm.make_error(proto, msg)
                    }
                };
                return Err(Val::of(err));
            }
        };
        self.eval_compiled(&compiled)
    }

    /// A new `Error`, to throw: the function's `Err`.
    pub fn error(&mut self, message: &str) -> Val<'a> {
        let proto = self.vm.realm.error_proto;
        let message = crate::strings::external_text(message.to_owned());
        Val::of(self.vm.make_error(proto, &message))
    }

    /// A new `TypeError`, to throw.
    pub fn type_error(&mut self, message: &str) -> Val<'a> {
        let message = crate::strings::external_text(message.to_owned());
        Val::of(self.vm.type_error(&message))
    }
}

const _: () = {
    const fn owned<T: Send + 'static>() {}
    owned::<Session>();
};
