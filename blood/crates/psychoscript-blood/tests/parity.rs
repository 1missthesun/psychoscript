//! Parity tests for the Rust-over-C11-ABI embedder: every behavior the Blood library offers a host,
//! exercised through `psychoscript_blood::Runtime` and nothing else.

use psychoscript_blood::serde_json::{self, Value as Json, json};
use psychoscript_blood::{
    HostError, HostFunction, HostValue, Limits, Runtime, Session, Translate, TranslateFunctions,
    abi_version, from_bytes, reference_tools_namespace, to_bytes,
};

/// A successful outcome's value.
fn value(outcome: &psychoscript_blood::Outcome) -> Json {
    match &outcome.result {
        Ok(value) => value.clone(),
        Err(diagnostic) => panic!("the run failed: {diagnostic}"),
    }
}

/// A failed outcome's diagnostic.
fn error(outcome: &psychoscript_blood::Outcome) -> psychoscript_blood::Diagnostic {
    match &outcome.result {
        Ok(value) => panic!("the run succeeded with {value}"),
        Err(diagnostic) => diagnostic.clone(),
    }
}

/// JSON equality where numbers compare by value, so `3` equals `3.0`: an outcome's `Number(20.0)`
/// equals `json!(20)`'s `Number(20)`, as `conformance.rs`'s `same` does.
fn same(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Number(x), Json::Number(y)) => x.as_f64() == y.as_f64(),
        (Json::Array(x), Json::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y))
        }
        (Json::Object(x), Json::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y)
                    .all(|((kx, vx), (ky, vy))| kx == ky && same(vx, vy))
        }
        _ => a == b,
    }
}

/// Asserts two JSON values are the same in `same`'s sense, showing both when they are not.
#[track_caller]
fn assert_same(actual: &Json, expected: &Json) {
    assert!(
        same(actual, expected),
        "expected {expected}\n     got {actual}"
    );
}

fn tool_runtime() -> Runtime {
    Runtime::new().namespace("tools", reference_tools_namespace())
}

#[test]
fn abi_version_is_one() {
    assert_eq!(abi_version(), 1);
}

#[test]
fn sync_host_function() {
    let double = HostFunction::new(|args, _| {
        Ok(HostValue::from(
            args.first().and_then(HostValue::as_f64).unwrap_or(0.0) * 2.0,
        ))
    })
    .length(1);
    let runtime = Runtime::new().host_fn("double", double);
    assert_same(&value(&runtime.execute("return double(21)")), &json!(42.0));
    assert_same(
        &value(&runtime.execute("return [double(1), double(2), double(3)].join(\",\")")),
        &json!("2,4,6"),
    );
}

#[test]
fn async_host_function() {
    let greet = HostFunction::new_async(|args| async move {
        let name = args
            .first()
            .and_then(HostValue::as_str)
            .unwrap_or("world")
            .to_owned();
        Ok(HostValue::from(format!("hello {name}")))
    })
    .length(1);
    let runtime = Runtime::new().host_fn("greet", greet);
    assert_same(
        &value(&runtime.execute("return await greet(\"blood\")")),
        &json!("hello blood"),
    );
    assert_same(
        &value(&runtime.execute("return await greet().then((v) => v.toUpperCase())")),
        &json!("HELLO WORLD"),
    );
}

#[test]
fn async_host_function_failure_rejects() {
    let refuse = HostFunction::new_async(|_| async { Err(HostError::not_found("nothing to see")) });
    let runtime = Runtime::new().host_fn("refuse", refuse);
    let outcome =
        runtime.execute("try { await refuse() } catch (e) { return [e.name, e.message] }");
    assert_same(&value(&outcome), &json!(["Error", "nothing to see"]));
}

#[test]
fn durable_host_call_suspends_and_resumes() {
    let job = HostFunction::new(|_, _| Ok(HostValue::Null))
        .durable()
        .length(1);
    let runtime = Runtime::new().host_fn("job", job);
    let outcome =
        runtime.execute_resumable("const answer = await job({ n: 5 })\nreturn answer * 2");
    assert!(outcome.suspended, "the run should suspend: {outcome:?}");
    let pending = outcome.pending.expect("a pending call");
    assert!(pending.path.ends_with("job"), "path: {}", pending.path);
    assert_same(&pending.args, &json!([{ "n": 5 }]));
    let resumed = runtime.resume_call(pending.call_id, Ok(json!(10)));
    assert!(!resumed.suspended);
    assert_same(&value(&resumed), &json!(20.0));
    assert_eq!(runtime.pending_call(), None);
}

#[test]
fn durable_host_call_can_fail() {
    let job = HostFunction::new(|_, _| Ok(HostValue::Null)).durable();
    let runtime = Runtime::new().host_fn("job", job);
    let outcome = runtime.execute_resumable("return await job()");
    let pending = outcome.pending.expect("a pending call");
    let resumed = runtime.resume_call(
        pending.call_id,
        Err(HostError::not_found("no result today")),
    );
    let diagnostic = error(&resumed);
    assert_eq!(diagnostic.kind, "NotFound");
    assert!(diagnostic.message.contains("no result today"));
}

#[test]
fn zero_copy_typed_array_lending() {
    let digest = HostFunction::new(|_, lent| {
        let typed = lent.expect("a lent typed array");
        assert_eq!(typed.kind_name(), "Float32Array");
        assert_eq!(typed.len(), 3);
        assert_eq!(typed.byte_len(), 12);
        Ok(HostValue::from(
            typed.bytes.iter().map(|byte| *byte as u64).sum::<u64>() as f64,
        ))
    });
    let runtime = Runtime::new().host_fn("digest", digest);
    assert_same(
        &value(&runtime.execute("const v = new Float32Array([1, 2, 3])\nreturn digest(v)")),
        &json!(383.0),
    );

    let tools = tool_runtime();
    assert_same(
        &value(&tools.execute("const v = new Float32Array([1, 2, 3])\nreturn tools.upload(v)")),
        &json!(383.0),
    );
    assert_same(
        &value(&tools.execute("return tools.upload(new Uint8Array([1, 2, 3]))")),
        &json!(6.0),
    );
    assert_same(
        &value(&tools.execute("return tools.upload([1, 2, 3])")),
        &json!(383.0),
    );
}

#[test]
fn tools_namespace_matches_the_reference() {
    let runtime = tool_runtime();
    assert_same(
        &value(&runtime.execute("return [Object.keys(tools), Object.keys(tools.git)]")),
        &json!([["echo", "fail", "git", "upload"], ["status"]]),
    );
    assert_same(
        &value(&runtime.execute(
            "return [await tools.echo({ id: 7 }), await tools.echo(1), (await tools.git.status({})).branch]"
        )),
        &json!([7, null, "main"]),
    );
    assert_same(
        &value(&runtime.execute("return await tools.nope({}).catch((e) => [e.name, e.message])")),
        &json!(["Error", "No function at tools.nope."]),
    );
    assert_eq!(
        error(&runtime.execute("return await tools.fail({})")).kind,
        "HostFailure"
    );
}

#[test]
fn thrown_errors_carry_kind_message_and_location() {
    let runtime = Runtime::new();
    let outcome = runtime.execute("const x = 1\nthrow new Error(\"boom\")");
    let diagnostic = error(&outcome);
    assert_eq!(diagnostic.kind, "ExecutionFailure");
    assert!(
        diagnostic.message.contains("boom"),
        "{}",
        diagnostic.message
    );
    let (line, column) = diagnostic.location.expect("a located failure");
    assert_eq!(line, 2, "the throw is on line 2: {diagnostic}");
    assert!(column >= 1, "a 1-based column: {diagnostic}");

    let syntax = runtime.execute("return (");
    assert_eq!(error(&syntax).kind, "ParseError");
}

#[test]
fn max_steps_limit() {
    let runtime = Runtime::new().limits(Limits {
        max_steps: Some(1_000),
        ..Limits::default()
    });
    let diagnostic = error(&runtime.execute("let i = 0\nwhile (true) { i += 1 }"));
    assert_eq!(diagnostic.kind, "StepExceeded");
}

#[test]
fn timeout_limit() {
    let runtime = Runtime::new().limits(Limits {
        timeout_ms: Some(50),
        ..Limits::default()
    });
    let diagnostic = error(&runtime.execute("let i = 0\nwhile (true) { i += 1 }"));
    assert_eq!(diagnostic.kind, "TimeoutExceeded");
}

#[test]
fn slice_limit() {
    let runtime = Runtime::new().limits(Limits {
        slice_ms: Some(5),
        ..Limits::default()
    });
    let diagnostic =
        error(&runtime.execute("let i = 0\nwhile (i < 100000000) { i += 1 }\nreturn i"));
    assert_eq!(diagnostic.kind, "SliceExceeded");
}

#[test]
fn max_heap_limit() {
    let runtime = Runtime::new().limits(Limits {
        max_heap_bytes: Some(1 << 20),
        ..Limits::default()
    });
    let diagnostic = error(
        &runtime.execute("const kept = []\nwhile (true) { kept.push(new Array(1000).fill(0)) }"),
    );
    assert_eq!(diagnostic.kind, "MemoryLimitExceeded");
}

#[test]
fn max_value_depth_limit() {
    let runtime = Runtime::new().limits(Limits {
        max_value_depth: Some(4),
        ..Limits::default()
    });
    let diagnostic =
        error(&runtime.execute(
            "let nested = []\nfor (let i = 0; i < 20; i++) nested = [nested]\nreturn nested",
        ));
    assert_eq!(diagnostic.kind, "ExecutionFailure");
    assert!(
        diagnostic.message.contains("depth"),
        "message: {}",
        diagnostic.message
    );
}

#[test]
fn max_output_bytes_limit() {
    let runtime = Runtime::new().limits(Limits {
        max_output_bytes: Some(64),
        ..Limits::default()
    });
    let outcome =
        runtime.execute("for (let i = 0; i < 100; i++) console.log(\"x\".repeat(40))\nreturn 1");
    assert!(outcome.truncated, "the output should be truncated");
}

#[test]
fn max_source_bytes_limit() {
    let runtime = Runtime::new().limits(Limits {
        max_source_bytes: Some(16),
        ..Limits::default()
    });
    let diagnostic = error(&runtime.execute("return 1 + 1 + 1 + 1 + 1 + 1"));
    assert_eq!(diagnostic.kind, "ParseError");
    assert!(
        diagnostic.message.contains("larger"),
        "message: {}",
        diagnostic.message
    );
}

#[test]
fn gc_stress_and_weakmap_ephemerons() {
    let runtime = Runtime::new();
    let outcome = runtime.execute(
        "const wm = new WeakMap()\n\
         const key = {}\n\
         wm.set(key, { v: 7 })\n\
         let sink = 0\n\
         for (let i = 0; i < 20000; i++) {\n\
           const scratch = { i }\n\
           wm.set(scratch, i)\n\
           if (i % 2 === 0) sink += wm.get(key).v\n\
         }\n\
         return [sink, wm.has(key), wm.get(key).v]",
    );
    assert_same(&value(&outcome), &json!([70000, true, 7]));
    assert!(runtime.heap_bytes() > 0);
    let after = runtime.gc_collect();
    assert!(after > 0, "the heap should hold the live key");
}

#[test]
fn typed_arrays_dataview_arraybuffer_and_buffer() {
    let runtime = Runtime::new();
    let outcome = runtime.execute(
        "const buffer = new ArrayBuffer(8)\n\
         const view = new DataView(buffer)\n\
         view.setUint32(0, 0x01020304, true)\n\
         const bytes = new Uint8Array(buffer)\n\
         const f = new Float32Array([1.5, -2.5])\n\
         const b = Buffer.from([1, 2, 3])\n\
         return [view.getUint32(0, true), bytes[0], Array.from(bytes).join(\",\"), f[1], f.length, b.length]",
    );
    assert_same(
        &value(&outcome),
        &json!([16909060, 4, "4,3,2,1,0,0,0,0", -2.5, 2, 3]),
    );
}

#[test]
fn suspend_snapshot_resume_across_runtimes() {
    let job = HostFunction::new(|_, _| Ok(HostValue::Null)).durable();
    let runtime = Runtime::new().host_fn("job", job);
    let outcome = runtime.execute_resumable(
        "const first = await job({ step: 1 })\nconst second = await job({ step: 2 })\nreturn first + second",
    );
    assert!(outcome.suspended);
    let pending = outcome.pending.clone().expect("a pending call");
    let bytes = to_bytes(&runtime).expect("the suspended run saves");
    drop(runtime);

    let job = HostFunction::new(|_, _| Ok(HostValue::Null)).durable();
    let mut restored = Runtime::new().host_fn("job", job);
    from_bytes(&mut restored, &bytes).expect("the run restores");
    let pending_again = restored.pending_call().expect("the call is still pending");
    assert_eq!(pending_again.call_id, pending.call_id);
    assert_same(&pending_again.args, &pending.args);
    let first = restored.resume_call(pending.call_id, Ok(json!(4)));
    assert!(first.suspended, "the second call should suspend");
    let second = first.pending.expect("a second pending call");
    let finished = restored.resume_call(second.call_id, Ok(json!(6)));
    assert_same(&value(&finished), &json!(10.0));
}

#[test]
fn session_calls_and_modules() {
    let runtime = Runtime::new();
    let (session, outcome) =
        runtime.session("let n = 0\nreturn { inc: () => ++n, get: () => n, add: (a, b) => a + b }");
    assert!(outcome.result.is_ok(), "session start: {outcome:?}");
    assert_same(&value(&session.call("add", &json!([2, 3]))), &json!(5.0));
    assert_same(&value(&session.call("inc", &json!([]))), &json!(1.0));
    assert_same(&value(&session.call("inc", &json!([]))), &json!(2.0));
    assert_same(&value(&session.call("get", &json!([]))), &json!(2.0));
    let module = session.eval_module("module.ps", "const twice = 2 * 2\nreturn twice");
    assert!(module.result.is_ok(), "module: {module:?}");
    assert_same(&value(&session.call("get", &json!([]))), &json!(2.0));
}

#[test]
fn session_snapshot_roundtrip() {
    let runtime = Runtime::new();
    let (session, _) = runtime.session("let n = 0\nreturn { inc: () => ++n, get: () => n }");
    assert_same(&value(&session.call("inc", &json!([]))), &json!(1.0));
    assert_same(&value(&session.call("inc", &json!([]))), &json!(2.0));
    let bytes = session.to_bytes().expect("the session saves");
    drop(session);
    drop(runtime);
    let restored = Session::from_bytes(&bytes).expect("the session restores");
    assert_same(&value(&restored.call("get", &json!([]))), &json!(2.0));
    assert_same(&value(&restored.call("inc", &json!([]))), &json!(3.0));
}

#[test]
fn compiled_program_runs_repeatedly() {
    let runtime = Runtime::new();
    let program = runtime
        .compile("let s = 0\nfor (let i = 0; i < 10; i++) s += i\nreturn s")
        .expect("the program compiles");
    assert_same(&value(&runtime.execute_compiled(&program)), &json!(45.0));
    assert_same(&value(&runtime.execute_compiled(&program)), &json!(45.0));
    let broken = runtime.compile("return (");
    assert!(broken.is_err());
    assert_eq!(broken.err().unwrap().kind, "ParseError");
}

#[test]
fn bindings_install_globals() {
    let runtime = Runtime::new().bindings(json!({ "n": 2, "cfg": { "name": "demo" } }));
    assert_same(
        &value(&runtime.execute("return [n * 2, cfg.name.toUpperCase()]")),
        &json!([4, "DEMO"]),
    );
}

#[test]
fn translate_drops_functions() {
    let runtime = Runtime::new().translate(Translate {
        functions: TranslateFunctions::Drop,
        promises: Default::default(),
    });
    assert_same(
        &value(&runtime.execute("return { a: 1, f: () => 2 }")),
        &json!({ "a": 1 }),
    );
}

#[test]
fn four_threads_run_independently() {
    let handles: Vec<std::thread::JoinHandle<Json>> = (0..4)
        .map(|_| {
            std::thread::spawn(|| {
                let runtime = tool_runtime();
                let outcome = runtime.execute(
                    "let s = 0\nfor (let i = 0; i < 20000; i++) s += i\nreturn [s, await tools.echo({ id: 1 })]",
                );
                value(&outcome)
            })
        })
        .collect();
    for handle in handles {
        assert_same(
            &handle.join().expect("a thread panicked"),
            &json!([199990000, 1]),
        );
    }
}

#[test]
fn json_round_trip_and_order() {
    let runtime = Runtime::new();
    let outcome = runtime.execute("return { b: 1, a: [true, null, \"x\"], c: { d: 1.5 } }");
    let value = value(&outcome);
    let text = serde_json::to_string(&value).unwrap();
    assert_eq_keys(&text);
    assert_same(
        &value,
        &json!({ "b": 1, "a": [true, null, "x"], "c": { "d": 1.5 } }),
    );
}

/// Object keys keep the program's order, not serde_json's sorted order.
fn assert_eq_keys(text: &str) {
    assert_eq!(text, r#"{"b":1,"a":[true,null,"x"],"c":{"d":1.5}}"#);
}

#[test]
fn host_value_conversions() {
    let object = HostValue::object([
        ("n", HostValue::from(1.5)),
        ("s", HostValue::from("x")),
        ("b", HostValue::Bool(true)),
        ("a", HostValue::array([HostValue::Null])),
    ]);
    assert_same(
        &object.to_json(),
        &json!({ "n": 1.5, "s": "x", "b": true, "a": [null] }),
    );
    let typed = HostValue::TypedBytes {
        elem_kind: psychoscript_blood::ffi::ELEM_F32,
        bytes: vec![0, 0, 128, 63],
    };
    assert_same(&typed.to_json(), &json!({ "0": 1.0 }));
    assert_eq!(
        HostValue::from_json(&json!({ "$typed": ["Float32Array", [1, 2]] })),
        HostValue::TypedBytes {
            elem_kind: psychoscript_blood::ffi::ELEM_F32,
            bytes: vec![0, 0, 128, 63, 0, 0, 0, 64],
        }
    );
}

// ---------------------------------------------------------------------------
// Stage 2 Adversarial Security & DoS Regression Tests
// ---------------------------------------------------------------------------

fn fnv1a_u64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn wrap_psb1_snapshot(payload_json: &str) -> Vec<u8> {
    let payload = payload_json.as_bytes();
    let mut out = Vec::with_capacity(16 + payload.len());
    out.extend_from_slice(b"PSB1");
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&fnv1a_u64(payload).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

#[test]
fn panicking_host_callback_is_caught_safely() {
    let rt = Runtime::new().host_fn(
        "boom",
        HostFunction::new(|_args, _lent| -> Result<HostValue, HostError> {
            panic!("intentional host panic");
        }),
    );
    let out = rt.execute("return boom();");
    let err = out
        .result
        .expect_err("panicking host callback must return error, not abort");
    assert_eq!(err.kind, "ExecutionFailure");
    assert!(
        err.message.contains("panicked") || err.message.contains("intentional host panic"),
        "unexpected error message: {}",
        err.message
    );
}

#[test]
fn empty_uint8array_lends_as_some_empty_slice() {
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen_flag = seen.clone();
    let rt = Runtime::new().host_fn(
        "inspect_empty",
        HostFunction::new(move |_args, lent| {
            let typed = lent.ok_or_else(|| HostError::new("TypeError", "expected lent slice"))?;
            assert_eq!(typed.elem_kind, 0);
            assert!(typed.bytes.is_empty());
            seen_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(HostValue::Number(typed.bytes.len() as f64))
        }),
    );
    let out = rt.execute("return inspect_empty(new Uint8Array(0));");
    assert_same(&out.result.unwrap(), &json!(0));
    assert!(seen.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn hostile_snapshots_are_rejected_without_trapping() {
    // Take a real snapshot first to get valid baseline fields (builtin_watermark, str_base, source).
    let (session, start) = Runtime::new().session("let n = 1; return { get() { return n; } }");
    assert!(start.result.is_ok());
    let valid_bytes = session.to_bytes().expect("valid snapshot");
    let payload_str = std::str::from_utf8(&valid_bytes[16..]).expect("utf8 payload");

    // 1. Huge arena object id (OOM/hang vector)
    let huge_id = payload_str.replacen(
        "\"user_objs\":[",
        "\"user_objs\":[{\"id\":1099511627776,\"proto\":-1,\"flags\":0,\"kind\":0,\"alive\":true,\"props\":[]},",
        1,
    );
    assert!(
        Runtime::new()
            .from_bytes(&wrap_psb1_snapshot(&huge_id))
            .is_err()
    );

    // 2. Overflowing next_call_id (u64::MAX)
    let mut v: Json = serde_json::from_str(payload_str).unwrap();
    if let Some(obj) = v.as_object_mut() {
        obj.insert("next_call_id".to_owned(), json!(u64::MAX));
    }
    let bad_cid = wrap_psb1_snapshot(&serde_json::to_string(&v).unwrap());
    assert!(Runtime::new().from_bytes(&bad_cid).is_err());

    // 3. OOB TypedViewObj pointing at non-existent storage
    let oob_tv = payload_str.replacen(
        "\"user_objs\":[",
        "\"user_objs\":[{\"id\":9999,\"proto\":-1,\"flags\":0,\"kind\":14,\"alive\":true,\"props\":[],\"store_id\":999999,\"byte_offset\":0,\"byte_len\":64,\"elem_len\":16,\"elem_kind\":4,\"buffer_obj\":-1},",
        1,
    );
    assert!(
        Runtime::new()
            .from_bytes(&wrap_psb1_snapshot(&oob_tv))
            .is_err()
    );

    // 4. Cyclic prototype chain
    let cyclic = payload_str.replacen(
        "\"user_objs\":[",
        "\"user_objs\":[{\"id\":9001,\"proto\":9002,\"flags\":0,\"kind\":0,\"alive\":true,\"props\":[]},{\"id\":9002,\"proto\":9001,\"flags\":0,\"kind\":0,\"alive\":true,\"props\":[]},",
        1,
    );
    assert!(
        Runtime::new()
            .from_bytes(&wrap_psb1_snapshot(&cyclic))
            .is_err()
    );
}

#[test]
fn hostile_parser_and_compiler_dos_return_diagnostics() {
    let rt = Runtime::new();

    // Deeply nested array pattern: var [[[[...]]]] = 1
    let deep_pat = format!("var {}x{} = 1;", "[".repeat(400), "]".repeat(400));
    assert!(rt.execute(&deep_pat).result.is_err());

    // Deeply nested right-associative **
    let deep_pow = format!("return {}1;", "1**".repeat(400));
    assert!(rt.execute(&deep_pow).result.is_err());

    // Deeply chained `new new ...`
    let deep_new = format!("return {}Object();", "new ".repeat(400));
    assert!(rt.execute(&deep_new).result.is_err());

    // Deeply nested ternary `a?1:a?1:...`
    let deep_cond = format!("return {}0;", "true?1:".repeat(400));
    assert!(rt.execute(&deep_cond).result.is_err());

    // Exponential try/finally bytecode blowup (22 nested try/finally)
    let mut try_fin = String::from("let x = 0;");
    for _ in 0..22 {
        try_fin.push_str("try { ");
    }
    try_fin.push_str("x = 1;");
    for _ in 0..22 {
        try_fin.push_str(" } finally { x++; }");
    }
    try_fin.push_str("return x;");
    let _ = rt.execute(&try_fin); // must finish quickly with diagnostic or value, never OOM!

    // Deep member spine `a.a.a...`
    let deep_member = format!("let a = {{}}; return a{};", ".a".repeat(600));
    assert!(rt.execute(&deep_member).result.is_err());

    // Deep `Function.prototype.bind` chain (5000 links -> RangeError, never SIGSEGV!)
    let deep_bind = r#"
        let f = (x) => x + 1;
        for (let i = 0; i < 4200; i++) { f = f.bind(null); }
        try { f(1); return "no-throw"; } catch (e) { return e.name; }
    "#;
    let out = rt.execute(deep_bind);
    assert_same(&out.result.unwrap(), &json!("RangeError"));
}

#[test]
fn hostile_buffer_array_integrity_and_redos_do_not_trap() {
    let rt = Runtime::new();

    // Buffer.write oversize length clamped safely
    let w = rt.execute(
        "const b = Buffer.alloc(4); return [b.write('A'.repeat(100), 0, 100), b.toString('utf8')];",
    );
    assert_same(&w.result.unwrap(), &json!([4, "AAAA"]));

    // Buffer.readUInt8(2e19) throws RangeError instead of trapping
    let r = rt.execute(
        "try { Buffer.alloc(8).readUInt8(2e19); return 'no'; } catch (e) { return e.name; }",
    );
    assert_same(&r.result.unwrap(), &json!("RangeError"));

    // Buffer.toString with start > end returns "" safely
    let s = rt.execute("return Buffer.from('hello').toString('utf8', 5, 2);");
    assert_same(&s.result.unwrap(), &json!(""));

    // Frozen Object.defineProperty throws TypeError
    let f = rt.execute("const o = Object.freeze({ a: 1 }); try { Object.defineProperty(o, 'b', { value: 2 }); return 'no'; } catch (e) { return e.name; }");
    assert_same(&f.result.unwrap(), &json!("TypeError"));

    // Array.prototype.copyWithin shrinking via valueOf does not trap OOB
    let af = rt.execute("const a = [1, 2, 3, 4, 5]; a.copyWithin(0, { valueOf() { a.length = 1; return 0; } }, 5); return a.length;");
    assert_same(&af.result.unwrap(), &json!(1));

    // ReDoS catastrophic backtracking hits cumulative budget and throws catchable RangeError!
    let re = rt.execute(
        "try { /(a+)+$/.test('a'.repeat(30) + '!'); return 'no'; } catch (e) { return e.name; }",
    );
    assert_same(&re.result.unwrap(), &json!("RangeError"));
}

#[test]
fn failed_session_stays_poisoned_and_refuses_snapshot() {
    let (session, start) = Runtime::new()
        .limits(Limits {
            max_steps: Some(500),
            ..Limits::default()
        })
        .session("return { spin() { while (true) {} }, ok() { return 42; } }");
    assert!(start.result.is_ok());

    let killed = session.call("spin", &json!([]));
    let err1 = killed.result.expect_err("spin must hit StepExceeded");
    assert_eq!(err1.kind, "StepExceeded");

    // Subsequent call on the same session must stay permanently failed!
    let after = session.call("ok", &json!([]));
    let err2 = after.result.expect_err("failed session must stay failed");
    assert_eq!(err2.kind, "StepExceeded");

    // Snapshotting a failed session must be refused!
    assert!(session.to_bytes().is_err());
}

#[test]
fn grow_string_survives_snapshot_and_restore() {
    // `+` keeps a short result in the arena and gives a long one a grow buffer of its own. Both
    // shapes, a slice of one and a self-concat must come back byte for byte from a snapshot taken
    // in one runtime and restored in another.
    let (session, start) = Runtime::new().session(
        r#"
        const piece = "0123456789abcdefghij";
        let short = "";
        short = short + "ab";
        short = short + "cd";
        let long = "";
        for (let i = 0; i < 10; i++) long = long + piece;
        const slice = long.slice(7, 33);
        let repeated = long;
        repeated = repeated + repeated;
        return {
            short: () => short,
            shortLength: () => short.length,
            long: () => long,
            longLength: () => long.length,
            slice: () => slice,
            sliceLength: () => slice.length,
            repeated: () => repeated,
            repeatedLength: () => repeated.length,
            extend: () => long + "!",
        };
    "#,
    );
    assert!(start.result.is_ok(), "session start: {start:?}");

    /// One grow string's exact text and its exact `length`; every string here is ASCII, so the
    /// text's Rust byte length is its JavaScript code-unit length.
    fn assert_text(session: &Session, name: &str, text: &str) {
        assert_same(&value(&session.call(name, &json!([]))), &json!(text));
        assert_same(
            &value(&session.call(&format!("{name}Length"), &json!([]))),
            &json!(text.len()),
        );
    }

    let piece = "0123456789abcdefghij";
    let long_text = piece.repeat(10);
    let slice_text = &long_text[7..33];
    let repeated_text = long_text.repeat(2);

    assert_text(&session, "short", "abcd");
    assert_text(&session, "long", &long_text);
    assert_text(&session, "slice", slice_text);
    assert_text(&session, "repeated", &repeated_text);
    assert_same(
        &value(&session.call("extend", &json!([]))),
        &json!(format!("{long_text}!")),
    );

    let bytes = session.to_bytes().expect("the session saves");
    drop(session);

    // `Session::from_bytes` restores into a fresh runtime of its own.
    let restored = Session::from_bytes(&bytes).expect("the session restores");
    assert_text(&restored, "short", "abcd");
    assert_text(&restored, "long", &long_text);
    assert_text(&restored, "slice", slice_text);
    assert_text(&restored, "repeated", &repeated_text);
    // A restored grow-backed string can still take part in a fresh concatenation.
    assert_same(
        &value(&restored.call("extend", &json!([]))),
        &json!(format!("{long_text}!")),
    );
}

#[test]
fn grow_string_aliasing_branching_and_property_keys() {
    let outcome = Runtime::new().execute(
        r#"
        const piece = "0123456789abcdefghij";
        let x = "";
        for (let i = 0; i < 6; i++) x = x + piece;
        const before = x;
        const y = x + "a";
        const z = x + "b";
        let s = x;
        s = s + s;
        let key = x;
        key = key + "!";
        const o = {};
        o[x] = "grow-key";
        o.tail = 1;
        const m = new Map();
        m.set(x, "grow-map-key");
        m.set(s, "self");
        const lone = String.fromCharCode(0xD800);
        const loneLow = String.fromCharCode(0xDC00);
        const joined = [lone, "a", loneLow].join("");
        const pair = String.fromCharCode(0xD83D, 0xDE00);
        return {
            xUnchanged: x === before,
            xLength: x.length,
            yIsXPlusA: y === before + "a",
            zIsXPlusB: z === before + "b",
            yAndZDiffer: y !== z,
            yLength: y.length,
            zLength: z.length,
            sLength: s.length,
            sHalves: s.slice(0, x.length) === x && s.slice(x.length) === x,
            slice: x.slice(10, 70),
            tail: x.substring(x.length - 15),
            keyIsNew: key !== x,
            propValue: o[x],
            propKeyCount: Object.keys(o).length,
            propKeyIsX: Object.keys(o)[0] === x,
            propKeyLength: Object.keys(o)[0].length,
            propMiss: o[key] === undefined,
            mapValue: m.get(x),
            mapSelf: m.get(s),
            mapMiss: m.get(key) === undefined,
            mapSize: m.size,
            joinedLength: joined.length,
            joinedCodes: [joined.charCodeAt(0), joined.charCodeAt(1), joined.charCodeAt(2)],
            loneLength: lone.length,
            loneCode: lone.charCodeAt(0),
            loneLowCode: loneLow.charCodeAt(0),
            pairLength: pair.length,
            pairCodes: [pair.charCodeAt(0), pair.charCodeAt(1)],
            pairCodePoint: pair.codePointAt(0),
        };
    "#,
    );

    let piece = "0123456789abcdefghij";
    let x_text = piece.repeat(6);
    assert_same(
        &value(&outcome),
        &json!({
            "xUnchanged": true,
            "xLength": 120,
            "yIsXPlusA": true,
            "zIsXPlusB": true,
            "yAndZDiffer": true,
            "yLength": 121,
            "zLength": 121,
            "sLength": 240,
            "sHalves": true,
            "slice": &x_text[10..70],
            "tail": &x_text[105..],
            "keyIsNew": true,
            "propValue": "grow-key",
            "propKeyCount": 2,
            "propKeyIsX": true,
            "propKeyLength": 120,
            "propMiss": true,
            "mapValue": "grow-map-key",
            "mapSelf": "self",
            "mapMiss": true,
            "mapSize": 2,
            "joinedLength": 3,
            "joinedCodes": [55296, 97, 56320],
            "loneLength": 1,
            "loneCode": 55296,
            "loneLowCode": 56320,
            "pairLength": 2,
            "pairCodes": [55357, 56832],
            "pairCodePoint": 128512,
        }),
    );
}

#[test]
fn json_stringify_mutating_getters_and_edge_cases() {
    // B-1 and B-2 from the adversarial audit: a member's getter shrinking the array or deleting a
    // sibling key during the walk must not trap it.
    let outcome = Runtime::new().execute(
        r#"
        const a = [{ get x() { a.length = 0; return 1; } }, 2];
        const shrinking = JSON.stringify(a);
        const o = { a: { get x() { delete o.b; return 1; } }, b: 2 };
        const deleted = JSON.stringify(o);

        const proto = JSON.parse('{"__proto__":{"x":1},"a":1}');
        const dup = JSON.parse('{"a":1,"a":2}');
        const astralParsed = JSON.parse('"\\ud83d\\ude00"');
        let leadingZero = "none";
        try { JSON.parse("01"); } catch (e) { leadingZero = e.name; }
        const negativeZero = JSON.parse("-0");

        return {
            shrinking,
            shrinkingFirst: JSON.parse(shrinking)[0].x,
            deleted,
            edge: [
                JSON.stringify(-0),
                JSON.stringify(NaN),
                JSON.stringify(Infinity),
                JSON.stringify(1e21),
            ],
            protoText: JSON.stringify(proto),
            protoOwn: Object.prototype.hasOwnProperty.call(proto, "__proto__"),
            protoValue: proto.__proto__.x,
            protoPrototypeUnchanged: Object.getPrototypeOf(proto) === Object.prototype,
            dupValue: dup.a,
            dupKeyCount: Object.keys(dup).length,
            lone: JSON.stringify(String.fromCharCode(0xD800)),
            astral: JSON.stringify(String.fromCharCode(0xD83D, 0xDE00)),
            astralParsedLength: astralParsed.length,
            astralParsedCodePoint: astralParsed.codePointAt(0),
            leadingZero,
            negativeZero: Object.is(negativeZero, -0),
            negativeZeroReciprocal: Object.is(1 / negativeZero, -Infinity),
        };
    "#,
    );

    let result = value(&outcome);
    // The walk may stop at the shrunken live length or keep the length it took at the start and
    // read the removed slot as undefined; both avoid the trap B-1 reported.
    let shrinking = result["shrinking"].as_str().expect("shrinking is a string");
    assert!(
        shrinking == "[{\"x\":1}]" || shrinking == "[{\"x\":1},null]",
        "a getter that shrinks its array must not trap the walk: {shrinking}"
    );
    assert_same(
        &result,
        &json!({
            "shrinking": shrinking,
            "shrinkingFirst": 1,
            "deleted": "{\"a\":{\"x\":1}}",
            "edge": ["0", "null", "null", "1e+21"],
            "protoText": "{\"__proto__\":{\"x\":1},\"a\":1}",
            "protoOwn": true,
            "protoValue": 1,
            "protoPrototypeUnchanged": true,
            "dupValue": 2,
            "dupKeyCount": 1,
            "lone": "\"\\ud800\"",
            "astral": "\"\u{1F600}\"",
            "astralParsedLength": 2,
            "astralParsedCodePoint": 128512,
            "leadingZero": "SyntaxError",
            "negativeZero": true,
            "negativeZeroReciprocal": true,
        }),
    );
}

#[test]
fn array_copywithin_shrink_and_simd_typed_roundtrip() {
    let outcome = Runtime::new().execute(
        r#"
        // copyWithin converts its target first; that valueOf shrinks the receiver below the range
        // it was about to copy, so the removed slots read as holes instead of trapping.
        const a = [1, 2, 3, 4, 5];
        a.copyWithin({ valueOf() { a.length = 2; return 0; } }, 3);

        // A stable sort keeps equal keys in insertion order, and a comparator that throws leaves
        // the receiver untouched.
        const records = [{ k: 1, v: "a" }, { k: 2, v: "b" }, { k: 1, v: "c" }, { k: 3, v: "d" }];
        const sorted = records.slice().sort((x, y) => x.k - y.k).map((r) => r.v).join("");
        const original = [3, 1, 2];
        let thrown = "none";
        try { original.sort(() => { throw new RangeError("boom"); }); } catch (e) { thrown = e.name; }

        // Deleting an entry that forEach has not reached skips it; adding one appends it to the
        // walk. Churn then overwrites and deletes keys already present.
        const map = new Map([["a", 1], ["b", 2], ["c", 3]]);
        const seen = [];
        map.forEach((v, k) => { seen.push(k); if (k === "a") map.delete("b"); if (k === "c") map.set("d", 4); });
        const mapSizeBefore = map.size;
        const set = new Set([1, 2, 3]);
        const setSeen = [];
        set.forEach((v) => { setSeen.push(v); if (v === 1) { set.delete(2); set.add(4); } });
        for (let i = 0; i < 100; i++) {
            map.set("k" + (i % 5), i);
            if (i % 7 === 0) map.delete("k" + (i % 3));
        }

        // Object.assign runs the target's setter for each copied key; a setter that adds another
        // own property does not disturb the keys still to come.
        const target = { seen: 0 };
        Object.defineProperty(target, "x", {
            set(v) { this.seen = this.seen + 1; this.doubled = v * 2; },
            get() { return this.doubled; },
            enumerable: true,
            configurable: true,
        });
        Object.assign(target, { x: 7, y: 1 });

        const fill = new Uint8Array(8);
        fill.fill(7, 2, 5);
        const buf = Buffer.alloc(8);
        buf.fill(0xAB, 1, 4);
        const s16 = Buffer.from([1, 2, 3, 4]);
        s16.swap16();
        const s32 = Buffer.from([1, 2, 3, 4, 5, 6, 7, 8]);
        s32.swap32();
        const s64 = Buffer.from([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        s64.swap64();

        // A 64-byte buffer crosses several SIMD lanes: fill it, hex/base64 it, and swap it twice so
        // every lane must come back unchanged.
        const wide = new Uint8Array(64);
        for (let i = 0; i < 64; i++) wide[i] = i;
        wide.fill(0xFF, 8, 56);
        const wideHex = wide.toHex();
        const wideAgain = Buffer.from(wide);
        const wide16 = Buffer.from(wide);
        wide16.swap16();
        wide16.swap16();
        const wide32 = Buffer.from(wide);
        wide32.swap32();
        wide32.swap32();
        const wide64 = Buffer.from(wide);
        wide64.swap64();
        wide64.swap64();

        return {
            copyLength: a.length,
            copyHoles: !(0 in a) && !(1 in a) && typeof a[0] === "undefined" && typeof a[1] === "undefined",
            sorted,
            thrown,
            original: original.join(","),
            mapSeen: seen.join(","),
            mapSize: mapSizeBefore,
            mapHasB: map.has("b"),
            mapGetD: map.get("d"),
            churnSize: map.size,
            churnK4: map.get("k4"),
            churnK2: map.has("k2"),
            churnK0: map.has("k0"),
            setSeen: setSeen.join(","),
            setSize: set.size,
            setHas2: set.has(2),
            setHas4: set.has(4),
            assignX: target.x,
            assignY: target.y,
            assignSeen: target.seen,
            fill: Array.from(fill).join(","),
            bufHex: buf.toString("hex"),
            hex: Uint8Array.fromHex("deadbeef").toHex(),
            b64: Uint8Array.fromBase64("aGVsbG8=").toBase64(),
            bufferHex: Buffer.from("hello").toString("hex"),
            bufferBase64: Buffer.from("hello").toString("base64"),
            bufferFromHex: Buffer.fromHex("deadbeef").toString("hex"),
            bufferFromBase64: Buffer.fromBase64("aGVsbG8=").toString("utf8"),
            swap16: s16.toString("hex"),
            swap32: s32.toString("hex"),
            swap64: s64.toString("hex"),
            wideHexLength: wideHex.length,
            wideHexRound: Uint8Array.fromHex(wideHex).toHex() === wideHex,
            wideBase64Round: Uint8Array.fromBase64(wide.toBase64()).toHex() === wideHex,
            wideSwap16Round: wide16.toString("hex") === wideAgain.toString("hex"),
            wideSwap32Round: wide32.toString("hex") === wideAgain.toString("hex"),
            wideSwap64Round: wide64.toString("hex") === wideAgain.toString("hex"),
            wideEdges: [wide[7], wide[8], wide[55], wide[56]],
        };
    "#,
    );

    assert_same(
        &value(&outcome),
        &json!({
            "copyLength": 2,
            "copyHoles": true,
            "sorted": "acbd",
            "thrown": "RangeError",
            "original": "3,1,2",
            "mapSeen": "a,c,d",
            "mapSize": 3,
            "mapHasB": false,
            "mapGetD": 4,
            "churnSize": 7,
            "churnK4": 99,
            "churnK2": false,
            "churnK0": true,
            "setSeen": "1,3,4",
            "setSize": 3,
            "setHas2": false,
            "setHas4": true,
            "assignX": 14,
            "assignY": 1,
            "assignSeen": 1,
            "fill": "0,0,7,7,7,0,0,0",
            "bufHex": "00ababab00000000",
            "hex": "deadbeef",
            "b64": "aGVsbG8=",
            "bufferHex": "68656c6c6f",
            "bufferBase64": "aGVsbG8=",
            "bufferFromHex": "deadbeef",
            "bufferFromBase64": "hello",
            "swap16": "02010403",
            "swap32": "0403020108070605",
            "swap64": "0807060504030201100f0e0d0c0b0a09",
            "wideHexLength": 128,
            "wideHexRound": true,
            "wideBase64Round": true,
            "wideSwap16Round": true,
            "wideSwap32Round": true,
            "wideSwap64Round": true,
            "wideEdges": [7, 255, 255, 56],
        }),
    );
}

#[test]
fn stage3_limits_nested_short_loops_and_infinite_iterators() {
    // CRITICAL #1: short nested callback loops must still trip max_steps / timeout_ms.
    let lim = Limits {
        max_steps: Some(5_000),
        ..Limits::default()
    };
    let rt = Runtime::new().limits(lim);
    let out = rt.execute("return Array.from({ length: 50000 }, (_, i) => i + 1).length;");
    assert!(
        out.result.is_err(),
        "nested Array.from callback must hit max_steps"
    );

    // HIGH #11: infinite Iterator helper chains must hit max_steps cleanly.
    let out_to_arr = rt.execute(
        "return Iterator.from({ next() { return { value: 1, done: false }; } }).toArray();",
    );
    assert!(
        out_to_arr.result.is_err(),
        "infinite Iterator.toArray must hit max_steps"
    );

    let out_filter = rt.execute(
        "return Iterator.from({ next() { return { value: 1, done: false }; } }).filter(() => false).toArray();",
    );
    assert!(
        out_filter.result.is_err(),
        "infinite Iterator.filter must hit max_steps"
    );

    let out_reduce = rt.execute(
        "return Iterator.from({ next() { return { value: 1, done: false }; } }).reduce((a, b) => a + b, 0);",
    );
    assert!(
        out_reduce.result.is_err(),
        "infinite Iterator.reduce must hit max_steps"
    );

    // MED #16: huge array-like in Function.prototype.apply must hit limits.
    let out_apply = rt.execute("return ((...xs) => xs.length).apply(null, { length: 100000000 });");
    assert!(
        out_apply.result.is_err(),
        "huge array-like apply must hit max_steps"
    );

    // MED #22: flatMap inner copy loop must hit limits.
    let out_flat = rt.execute(
        "const big = new Array(2000).fill(1); return [1, 2, 3, 4, 5].flatMap(() => big).length;",
    );
    assert!(
        out_flat.result.is_err(),
        "flatMap inner copy loop must hit max_steps"
    );
}

#[test]
fn stage3_dense_holes_and_sparse_arrays() {
    let outcome = Runtime::new().execute(
        r#"
        // HIGH #2: dense array holes must never leak SLOT_UNINIT through fused OP_GET_ELEM*.
        const a = [1, , 3];
        const idx = 1;
        const holeLocal = a[idx];
        const holeConst = a[1];
        const holeDyn = a[0 + 1];
        const holeSum = (() => { let s = 0; const i = 1; s += a[i]; return Number.isNaN(s); })();

        // Prototype element lookup through a hole.
        Array.prototype[1] = 20;
        const child = [1, , 3];
        const ci = 1;
        const inherited = [child[1], child[ci]];
        delete Array.prototype[1];

        // HIGH #3 & MED #15: sparse array behavior across push, map, for..of, JSON.stringify.
        const sp = [];
        sp[100000] = 42;
        const isArr = Array.isArray(sp);
        const lenBefore = sp.length;
        const pushedLen = sp.push(99);
        const spRead = [sp[0] === undefined, sp[100000], sp[100001]];

        const spSmall = [];
        spSmall[100000] = 1;
        spSmall.length = 3;
        spSmall[2] = 7;
        const spJson = JSON.stringify(spSmall);
        const spIter = [];
        for (const v of spSmall) spIter.push(v === undefined ? null : v);
        const spMapped = spSmall.map((x) => x * 2);

        // Huge sparse arrays must reject spread / Buffer.from / Buffer.concat in O(1) without hanging.
        const huge = [1, 2];
        huge[4294967294] = "end";
        let spreadErr = "ok";
        try { const _x = [...huge]; } catch (e) { spreadErr = e.name; }
        let bufFromErr = "ok";
        try { const a = []; a[50000000] = 1; Buffer.from(a); } catch (e) { bufFromErr = e.name; }
        let bufConcatErr = "ok";
        try { const a = []; a[10000000] = Buffer.of(1); Buffer.concat(a); } catch (e) { bufConcatErr = e.name; }

        return {
            spreadErr,
            bufFromErr,
            bufConcatErr,
            holeLocalUndef: holeLocal === undefined && typeof holeLocal === "undefined",
            holeConstUndef: holeConst === undefined && typeof holeConst === "undefined",
            holeDynUndef: holeDyn === undefined && typeof holeDyn === "undefined",
            holeSum,
            inherited,
            isArr,
            lenBefore,
            pushedLen,
            spRead,
            spJson,
            spIter,
            spMappedLen: spMapped.length,
            spMapped2: spMapped[2],
            spMapped0Hole: !(0 in spMapped),
        };
    "#,
    );

    assert_same(
        &value(&outcome),
        &json!({
            "spreadErr": "RangeError",
            "bufFromErr": "RangeError",
            "bufConcatErr": "RangeError",
            "holeLocalUndef": true,
            "holeConstUndef": true,
            "holeDynUndef": true,
            "holeSum": true,
            "inherited": [20, 20],
            "isArr": true,
            "lenBefore": 100001,
            "pushedLen": 100002,
            "spRead": [true, 42, 99],
            "spJson": "[null,null,7]",
            "spIter": [null, null, 7],
            "spMappedLen": 3,
            "spMapped2": 14,
            "spMapped0Hole": true,
        }),
    );
}

#[test]
fn stage3_compiler_tdz_patterns_and_switch_const() {
    let outcome = Runtime::new().execute(
        r#"
        // HIGH #4: loop-body binding patterns reading a later lexical binding must hit TDZ.
        let tdzKey = "none";
        try {
            for (let i = 0; i < 2; i++) {
                const { [x]: a } = { 1: 2 };
                const x = 1;
                void a;
            }
        } catch (e) {
            tdzKey = e.name;
        }

        let tdzDefault = "none";
        try {
            for (let i = 0; i < 2; i++) {
                const [a = y] = [];
                const y = 1;
                void a;
            }
        } catch (e) {
            tdzDefault = e.name;
        }

        // MED #14: switch_bound const jumped over must throw ReferenceError, not fold 42.
        let tdzSwitch = "none";
        try {
            switch (1) {
                case 0:
                    const c = 42;
                case 1:
                    tdzSwitch = "folded:" + c;
                    break;
            }
        } catch (e) {
            tdzSwitch = e.name;
        }

        return { tdzKey, tdzDefault, tdzSwitch };
    "#,
    );

    assert_same(
        &value(&outcome),
        &json!({
            "tdzKey": "ReferenceError",
            "tdzDefault": "ReferenceError",
            "tdzSwitch": "ReferenceError",
        }),
    );
}

#[test]
fn stage3_gc_lone_surrogates_grow_slice_limit_and_pinning() {
    // HIGH #5: unreachable lone-surrogate strings must be swept and not exhaust max_heap_bytes.
    let lim = Limits {
        max_heap_bytes: Some(256 * 1024),
        ..Limits::default()
    };
    let rt_surr = Runtime::new().limits(lim);
    let out_surr = rt_surr.execute(
        r#"
        const hi = String.fromCharCode(0xD800);
        let last = 0;
        for (let i = 0; i < 1500; i++) {
            const s = hi + "x".repeat(400) + i;
            last = s.length;
        }
        return last;
    "#,
    );
    assert!(
        out_surr.result.is_ok(),
        "unreachable lone surrogates should be swept cleanly: {:?}",
        out_surr.result
    );

    // HIGH #6: 2-byte slice pinning a huge grow buffer must trip max_heap_bytes.
    let rt_pin = Runtime::new().limits(lim);
    let out_pin = rt_pin.execute(
        r#"
        const kept = [];
        for (let i = 0; i < 8; i++) {
            let big = "a".repeat(200);
            for (let j = 0; j < 9; j++) big = big + big;
            kept.push(big.slice(0, 2));
        }
        return kept.length;
    "#,
    );
    assert!(
        out_pin.result.is_err(),
        "slices pinning multi-MB grow buffers must trip max_heap_bytes"
    );

    // HIGH #12 & #13: join and Object.groupBy preserve pinned roots across GC inside callbacks.
    let out_pin_ok = Runtime::new().execute(
        r#"
        const arr = [{ toString() { let t = ""; for (let i = 0; i < 200; i++) t += "z"; return "ok" + t.length; } }, "end"];
        const joined = arr.join("|");
        const items = [];
        for (let i = 0; i < 80; i++) items.push({ k: i % 4, v: i });
        const grouped = Object.groupBy(items, (item) => {
            const trash = new Array(20).fill(item.v);
            return "g" + (trash[0] % 4);
        });
        return {
            joined,
            g0: grouped.g0.length,
            g3: grouped.g3.length,
            sample: grouped.g1[0].v,
        };
    "#,
    );
    assert_same(
        &value(&out_pin_ok),
        &json!({
            "joined": "ok200|end",
            "g0": 20,
            "g3": 20,
            "sample": 1,
        }),
    );
}

#[test]
fn stage3_map_set_compaction_and_delete_reinsert_cursors() {
    let outcome = Runtime::new().execute(
        r#"
        // (a) 40-entry Map deleting k0..k36 in first iteration must visit k37, k38, k39.
        const m1 = new Map();
        const m2 = new Map();
        for (let i = 0; i < 40; i++) {
            m1.set("k" + i, i);
            m2.set("k" + i, i);
        }
        const seenForOf = [];
        for (const [k] of m1) {
            seenForOf.push(k);
            if (k === "k0") {
                for (let i = 0; i <= 36; i++) m1.delete("k" + i);
            }
        }
        const seenForEach = [];
        m2.forEach((_, k) => {
            seenForEach.push(k);
            if (k === "k0") {
                for (let i = 0; i <= 36; i++) m2.delete("k" + i);
            }
        });

        // (b) 100-entry drain via for..of and forEach must leave size === 0 for both Map & Set.
        const mDrain1 = new Map();
        const mDrain2 = new Map();
        const sDrain1 = new Set();
        const sDrain2 = new Set();
        for (let i = 0; i < 100; i++) {
            mDrain1.set("d" + i, i);
            mDrain2.set("d" + i, i);
            sDrain1.add(i);
            sDrain2.add(i);
        }
        let c1 = 0, c2 = 0, c3 = 0, c4 = 0;
        for (const [k] of mDrain1) { mDrain1.delete(k); c1++; }
        mDrain2.forEach((_, k) => { mDrain2.delete(k); c2++; });
        for (const v of sDrain1) { sDrain1.delete(v); c3++; }
        sDrain2.forEach((v) => { sDrain2.delete(v); c4++; });

        // (c) Delete-then-reinsert current key visits remaining entries AND revisits key at end.
        const mRe1 = new Map([["a", 1], ["b", 2], ["c", 3]]);
        const re1 = [];
        let did1 = false;
        for (const [k] of mRe1) {
            re1.push(k);
            if (k === "a" && !did1) {
                did1 = true;
                mRe1.delete("a");
                mRe1.set("a", 99);
            }
        }
        const mRe2 = new Map([["a", 1], ["b", 2], ["c", 3]]);
        const re2 = [];
        let did2 = false;
        mRe2.forEach((_, k) => {
            re2.push(k);
            if (k === "a" && !did2) {
                did2 = true;
                mRe2.delete("a");
                mRe2.set("a", 99);
            }
        });

        return {
            seenForOf,
            seenForEach,
            drains: [mDrain1.size, mDrain2.size, sDrain1.size, sDrain2.size, c1, c2, c3, c4],
            re1,
            re2,
        };
    "#,
    );

    assert_same(
        &value(&outcome),
        &json!({
            "seenForOf": ["k0", "k37", "k38", "k39"],
            "seenForEach": ["k0", "k37", "k38", "k39"],
            "drains": [0, 0, 0, 0, 100, 100, 100, 100],
            "re1": ["a", "b", "c", "a"],
            "re2": ["a", "b", "c", "a"],
        }),
    );
}

#[test]
fn stage3_json_stringify_freeze_host_depth_and_array_from() {
    let outcome = Runtime::new().execute(
        r#"
        // HIGH #9: mid-walk delete of earlier key inside getter and child toJSON never skips c.
        const o1 = { a: 1, get b() { delete o1.a; return 2; }, c: 3 };
        const s1 = JSON.stringify(o1);
        const o2 = { a: 1, b: { toJSON() { delete o2.a; return 2; } }, c: 3 };
        const s2 = JSON.stringify(o2);

        // HIGH #10: callable array element with toJSON invokes toJSON.
        const fnWithJson = () => {};
        fnWithJson.toJSON = () => 42;
        const s3 = JSON.stringify([fnWithJson]);

        // MED #20: mid-walk installation of Object.prototype.toJSON is observed.
        const o3 = {
            a: { toJSON() { Object.prototype.toJSON = function () { return "proto"; }; return "first"; } },
            b: { x: 1 },
        };
        let s4 = "";
        try {
            s4 = JSON.stringify(o3);
        } finally {
            delete Object.prototype.toJSON;
        }

        // MED #23: Object.freeze on non-empty TypedArray throws TypeError; empty succeeds.
        let freezeNonEmpty = "ok";
        try { Object.freeze(new Uint8Array(1)); } catch (e) { freezeNonEmpty = e.name; }
        const emptyTa = Object.freeze(new Uint8Array(0));
        const freezeEmpty = Object.isFrozen(emptyTa);

        // LOW #34: Array.from mapper receives exactly 2 args (value, index), not 3.
        const arities = Array.from([10, 20], function () { return arguments.length; });

        // MED #19: sync-completed async functions in a loop recycle coroutines cleanly.
        const f = async (n) => n + 1;
        let pSum = 0;
        for (let i = 0; i < 200; i++) pSum += await f(i);

        return { s1, s2, s3, s4, freezeNonEmpty, freezeEmpty, arities, pSum };
    "#,
    );

    assert_same(
        &value(&outcome),
        &json!({
            "s1": "{\"a\":1,\"b\":2,\"c\":3}",
            "s2": "{\"a\":1,\"b\":2,\"c\":3}",
            "s3": "[42]",
            "s4": "{\"a\":\"first\",\"b\":\"proto\"}",
            "freezeNonEmpty": "TypeError",
            "freezeEmpty": true,
            "arities": [2, 2],
            "pSum": 20100,
        }),
    );

    // MED #24: host_write_fast_json must honor configured max_value_depth.
    let lim = Limits {
        max_value_depth: Some(2),
        ..Limits::default()
    };
    let echo = HostFunction::new(|args, _| Ok(args.into_iter().next().unwrap_or(HostValue::Null)));
    let rt = Runtime::new().limits(lim).host_fn("echo", echo);
    let deep = rt.execute("return echo({ a: { b: { c: 1 } } });");
    assert!(
        deep.result.is_err(),
        "host call with nesting past max_value_depth=2 must fail: {:?}",
        deep.result
    );
}

#[test]
fn dax_labels_hooks_parts_origins_and_snapshots() {
    use psychoscript_blood::{DerivedVerdict, LabelVerdict};
    use std::sync::{Arc, Mutex};

    let seen_parts = Arc::new(Mutex::new(false));
    let seen_origin = Arc::new(Mutex::new(false));
    let sp = seen_parts.clone();
    let so = seen_origin.clone();

    let bindings = json!({
        "p": { "__ps_labeled": true, "value": "", "labels": ["pending:arn"] },
        "n": { "__ps_labeled": true, "value": 50, "labels": ["pending:n"] },
    });

    // 1. Take(true) on falsy pending string + Give declassification + parts + 1-step origin
    let rt = Runtime::new()
        .label_hook(move |dec_json| {
            if dec_json.contains("\"parts\":") {
                *sp.lock().unwrap() = true;
            }
            if dec_json.contains("\"origin\":") {
                *so.lock().unwrap() = true;
            }
            if dec_json.contains("\"Branch\"") {
                LabelVerdict::Take(true)
            } else {
                LabelVerdict::Allow
            }
        })
        .derive_hook(&["pending:"], |der_json| {
            if der_json.contains("\"op\":\"typeof\"") {
                DerivedVerdict::Give("\"declassified_num\"".to_owned())
            } else {
                DerivedVerdict::Allow
            }
        })
        .bindings(bindings.clone());

    let out = rt.execute(
        "const t = typeof n; const cmp = n > 10; const u = `pre-${p}/x`; if (p) { if (cmp) { if (u) return t; } } return 'no';",
    );
    assert_eq!(value(&out), json!("declassified_num"));
    assert!(
        *seen_parts.lock().unwrap(),
        "expected UTF-16 string parts in decision"
    );
    assert!(
        *seen_origin.lock().unwrap(),
        "expected 1-step origin in decision"
    );

    // 2. Abort skips catch and finally
    let rt_abort = Runtime::new()
        .label_hook(|dec_json| {
            if dec_json.contains("\"Branch\"") {
                LabelVerdict::Abort {
                    kind: "PlanCut".to_owned(),
                    message: "abort from rust".to_owned(),
                }
            } else {
                LabelVerdict::Allow
            }
        })
        .bindings(bindings.clone());
    let aborted = rt_abort.execute(
        "try { if (p) return 1; } catch (e) { return 'caught'; } finally { console.log('fin'); }",
    );
    let diag = aborted.result.expect_err("Abort must end run");
    assert_eq!(diag.kind, "PlanCut");
    assert!(diag.message.contains("abort from rust"));
    assert!(aborted.logs.is_empty(), "finally must not run after Abort");

    // 3. Labels survive session snapshot save/restore and plain runtime refuses labeled snapshot
    let rt_s1 = Runtime::new()
        .label_hook(|_| LabelVerdict::Allow)
        .bindings(bindings);
    let (sess1, start_out) = rt_s1.session("return { check() { if (p) return 1; return 2; } };");
    assert!(
        start_out.result.is_ok(),
        "session start failed: {:?}",
        start_out.result
    );
    let snap = sess1.to_bytes().unwrap();

    let mut rt_plain = Runtime::new();
    assert!(
        rt_plain.from_bytes(&snap).is_err(),
        "label-off runtime must refuse labeled snapshot"
    );

    let saw_branch_after_restore = Arc::new(Mutex::new(false));
    let sb = saw_branch_after_restore.clone();
    let mut rt_s2 = Runtime::new().label_hook(move |d| {
        if d.contains("\"Branch\"") && d.contains("pending:arn") {
            *sb.lock().unwrap() = true;
        }
        LabelVerdict::Take(true)
    });
    let sess2 = rt_s2.restore_session(&snap).unwrap();
    let res = sess2.call("check", &json!([]));
    assert_eq!(value(&res), json!(1));
    assert!(*saw_branch_after_restore.lock().unwrap());
}

#[test]
fn dax_psychoscript_std_and_cdylib_trap_isolation() {
    use psychoscript_blood::StdOptions;

    // 1. --cdylib trap isolation: real Blood trap MUST NOT kill the Rust host process!
    assert!(psychoscript_blood::trap_self_test(0).is_ok());
    let trap_err = psychoscript_blood::trap_self_test(1).expect_err("expected caught Blood trap");
    assert!(
        trap_err.contains("trap:") || trap_err.contains("bounds"),
        "unexpected trap message: {trap_err}"
    );

    // 2. Host immediately runs psychoscript-std (sealedBox, HMAC seal:true, process.exec { seal }, fetch SSRF)!
    let mut opts = StdOptions {
        http_restricted: true,
        http_deny_private_ips: true,
        ..StdOptions::default()
    };
    opts.env.insert("TOK".to_owned(), "hunter2".to_owned());

    let rt = Runtime::new().enable_std(&opts);
    let out = rt.execute(
        r#"
        const tok = env.get('TOK', { secret: true });
        const hex = '8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a';
        const pub = new Uint8Array(32);
        for (let i = 0; i < 32; i++) pub[i] = parseInt(hex.slice(i*2, i*2+2), 16);
        const box = await crypto.sealedBox(pub, tok);
        const k = await crypto.subtle.importKey('raw', tok, { name: 'HMAC', hash: 'SHA-256' }, false, ['sign', 'verify']);
        const sig = await crypto.subtle.sign({ name: 'HMAC', seal: true }, k, 'payload');
        const verified = await crypto.subtle.verify('HMAC', k, sig, 'payload');
        const ex = await process.exec(['/bin/sh', '-c', 'printf %s "$T"'], { env: { T: tok } });
        let ssrf = '';
        try { await fetch('http://127.0.0.1:9999/'); } catch (e) { ssrf = e.message; }
        return {
            handle: tok.startsWith('__secret_'),
            boxLen: box.length,
            sigHandle: typeof sig === 'string' && sig.startsWith('__secret_'),
            verified,
            execOut: ex.stdout,
            ssrfBlocked: ssrf.includes('private or reserved'),
        };
        "#,
    );
    assert_same(
        &value(&out),
        &json!({
            "handle": true,
            "boxLen": 55,
            "sigHandle": true,
            "verified": true,
            "execOut": "[secret]",
            "ssrfBlocked": true,
        }),
    );
}

#[test]
fn align010_limits_names_result_limit_and_located_object_string_stops() {
    use psychoscript_blood::{LimitNames, OBJECT_BYTES, STRING_BYTES};

    assert_eq!(OBJECT_BYTES, 64);
    assert_eq!(STRING_BYTES, 16);

    // 1. Default max_value_depth is 256
    let rt_default = Runtime::new();
    let d256 = rt_default.execute(
        "let o = 1; for (let i = 0; i < 256; i++) o = { o }; return JSON.stringify(o).length;",
    );
    assert_same(&value(&d256), &json!(1537.0));
    let d257 = rt_default.execute(
        "let o = 1; for (let i = 0; i < 257; i++) o = { o }; return JSON.stringify(o);",
    );
    assert!(error(&d257).message.contains("256"));

    // 2. max_result_bytes + LimitNames + max_output_bytes separation (#383)
    let rt_res = Runtime::new().limits(Limits {
        max_result_bytes: Some(10),
        names: LimitNames {
            max_result_bytes: Some("app.resultLimit"),
            ..LimitNames::default()
        },
        ..Limits::default()
    });
    let diag = error(&rt_res.execute("return '0123456789abcdef';"));
    assert_eq!(diag.kind, "ResultLimitExceeded");
    assert_eq!(
        diag.message,
        "The result is 18 bytes of JSON, over its limit of 10 bytes; raise app.resultLimit."
    );

    let rt_sep = Runtime::new().limits(Limits {
        max_result_bytes: Some(64),
        max_output_bytes: Some(8),
        ..Limits::default()
    });
    let sep_out = rt_sep.execute("console.log('aaaaaaaaaaaaaaaaaaaa'); return 'twelve_chars';");
    assert_same(&value(&sep_out), &json!("twelve_chars"));
    assert!(sep_out.truncated);

    // 3. Session::start skips max_result_bytes (< 4); Session::call enforces it
    let rt_sess = Runtime::new().limits(Limits {
        max_result_bytes: Some(2),
        ..Limits::default()
    });
    let (sess, started) = rt_sess.session(
        "return { ok() { return 1; }, big() { return 'abcdef'; } };",
    );
    assert!(started.result.is_ok(), "session start skips max_result_bytes: {:?}", started.result);
    assert_same(&value(&sess.call("ok", &json!([]))), &json!(1.0));
    assert_eq!(
        error(&sess.call("big", &json!([]))).kind,
        "ResultLimitExceeded"
    );

    // 4. Located ObjectLimitExceeded & StringLimitExceeded (#379 + #399 + #404)
    let rt_obj = Runtime::new().limits(Limits {
        max_objects: Some(1500),
        names: LimitNames {
            max_objects: Some("app.maxObjs"),
            ..LimitNames::default()
        },
        ..Limits::default()
    });
    let obj_diag = error(&rt_obj.execute(
        "const keep = [];\nfor (let i = 0; i < 5000; i++) {\n  keep.push({});\n}\nreturn keep.length;",
    ));
    assert_eq!(obj_diag.kind, "ObjectLimitExceeded");
    assert_eq!(obj_diag.location.map(|(l, _)| l), Some(3));
    assert!(obj_diag.message.contains("raise app.maxObjs."));

    let rt_str = Runtime::new().limits(Limits {
        max_strings: Some(1500),
        names: LimitNames {
            max_strings: Some("app.maxStrs"),
            ..LimitNames::default()
        },
        ..Limits::default()
    });
    let str_diag = error(&rt_str.execute(
        "const o = {};\nfor (let i = 0; i < 5000; i++) {\n  o[i] = 1;\n}\nreturn 1;",
    ));
    assert_eq!(str_diag.kind, "StringLimitExceeded");
    assert_eq!(str_diag.location.map(|(l, _)| l), Some(3));
    assert!(str_diag.message.contains("raise app.maxStrs."));

    // 5. Unlocated MemoryLimitExceeded with LimitNames.max_heap_bytes
    let rt_mem = Runtime::new().limits(Limits {
        max_heap_bytes: Some(16384),
        names: LimitNames {
            max_heap_bytes: Some("app.maxHeap"),
            ..LimitNames::default()
        },
        ..Limits::default()
    });
    let mem_diag = error(
        &rt_mem.execute("const a = []; for (let i = 0; i < 50000; i++) a.push({ x: i }); return a.length;"),
    );
    assert_eq!(mem_diag.kind, "MemoryLimitExceeded");
    assert_eq!(mem_diag.location, None);
    assert_eq!(
        mem_diag.message,
        "Execution exceeded its memory limit of 16384 bytes; raise app.maxHeap."
    );
}

#[test]
fn sync_dev_407_409_406_404_parity() {
    // 1. #407: Erasable TypeScript stripping parity via C11 ABI
    let rt_ts = Runtime::new().typescript(true);
    assert_same(
        &value(&rt_ts.execute(
            "export default interface A { x: number }\n\
             type Box<T> = { v: T }\n\
             const id = <T>(x: T): T => x\n\
             const b: Box<number> = { v: 40 as number } satisfies Box<number>\n\
             return id<number>(b.v!) + 2;",
        )),
        &json!(42.0),
    );
    // Strict namespace body checks
    for bad_ns in [
        "namespace X { ; }",
        "namespace X { declare const x: number }",
        "namespace X { export type { A } }",
        "namespace X { import A from \"m\" }",
        "module \"m\" {}",
        "export import A = B.C\nreturn 1",
    ] {
        let d = error(&rt_ts.execute(bad_ns));
        assert_eq!(d.kind, "UnsupportedSyntax", "{bad_ns}: {d}");
    }
    for ok_ns in [
        "namespace X {}\nreturn 3",
        "namespace X { export type T = number; export interface I { x: T } }\nreturn 3",
        "namespace X { declare const enum E { A } }\nreturn 3",
        "namespace X { declare global { interface Foo {} } }\nreturn 3",
        "declare namespace N { const x: number }\nreturn 3",
    ] {
        assert_same(&value(&rt_ts.execute(ok_ns)), &json!(3.0));
    }
    // "use strict" after erased decls vs wrapped directives
    for strict_src in [
        "type X = number\n\"use strict\"\nreturn 010",
        "export default interface A {}\n\"use strict\"\nreturn 010",
        "declare const g = (a: number): number => { return a! / 2 }\n\"use strict\"\nreturn 010",
        "type X = number\n\"use strict\"\nwith ({}) {}",
    ] {
        let d = error(&rt_ts.execute(strict_src));
        assert_eq!(d.kind, "ParseError", "{strict_src}: {d}");
    }
    for sloppy_src in [
        "\"use strict\" as string\nreturn 010",
        "\"use strict\"!\nreturn 010",
        "\"use strict\" satisfies string\nreturn 010",
    ] {
        assert_same(&value(&rt_ts.execute(sloppy_src)), &json!(8.0));
    }
    // Nested export default interface -> ParseError
    assert_eq!(
        error(&rt_ts.execute("function f() { export default interface A {} return 1 }\nreturn f()")).kind,
        "ParseError"
    );

    // 2. #409: describe_value fault isolation with labeled bindings
    let rt_lbl = Runtime::new()
        .label_hook(|_| psychoscript_blood::LabelVerdict::Allow)
        .bindings(json!({
            "lnum": { "__ps_labeled": true, "value": 1, "labels": ["from:x"] },
            "lnull": { "__ps_labeled": true, "value": null, "labels": ["from:x"] },
        }));
    assert_same(
        &value(&rt_lbl.execute(
            "const out = [];\n\
             try { class E extends lnum {} } catch (e) { out.push(e.message); }\n\
             out.push('after'.toUpperCase());\n\
             try { class E2 extends lnull {} } catch (e) { out.push(e.message); }\n\
             try { Object.defineProperty({}, 'x', { get: lnum }); } catch (e) { out.push(e.message); }\n\
             out.push('ok'.toUpperCase());\n\
             return out;",
        )),
        &json!([
            "Class extends value a number is not a constructor or null.",
            "AFTER",
            "Classes extending null are not supported.",
            "Getter must be a function: a number",
            "OK"
        ]),
    );

    // 3. #406: sync-module local cap at 65535 & object literal past 65536 props
    let rt_mod = Runtime::new().limits(Limits {
        max_source_bytes: Some(1024 * 1024),
        ..Limits::default()
    });
    let (sess, init) = rt_mod.session("return {};");
    assert!(init.result.is_ok());
    let mut over_locals = String::from("let ");
    for i in 0..=65_535usize {
        if i > 0 {
            over_locals.push(',');
        }
        over_locals.push('v');
        over_locals.push_str(&i.to_string());
    }
    over_locals.push_str("; return 0;");
    let mod_err = error(&sess.eval_module("over_locals.js", &over_locals));
    assert_eq!(mod_err.kind, "ParseError");
    assert!(mod_err.message.contains("65535"), "{}", mod_err.message);

    // 4. #404: RegExp zero-alloc reuse, rooted max_heap_bytes bursts, and duplicate JSON keys
    let rt_re = Runtime::new().limits(Limits {
        max_strings: Some(60_000),
        ..Limits::default()
    });
    assert_same(
        &value(&rt_re.execute(
            "const s = 'abc'; let n = 0;\n\
             for (let i = 0; i < 20000; i++) { if (/z/.test(s) === false && /z/.exec(s) === null) n++; }\n\
             return n;",
        )),
        &json!(20000.0),
    );
    let rt_heap = Runtime::new().limits(Limits {
        max_heap_bytes: Some(500_000),
        ..Limits::default()
    });
    for burst in [
        "const parts = 'a,'.repeat(30000).split(','); return parts.length;",
        "const m = 'a'.repeat(30000).match(/a/g); return m.length;",
        "const e = Object.entries('a'.repeat(6000)); return e.length;",
        "const k = Object.keys(new Array(20000).fill(1)); return k.length;",
        "const p = '[' + '{\"a\":1},'.repeat(11999) + '{\"a\":1}]'; return JSON.parse(p).length;",
    ] {
        let d = error(&rt_heap.execute(burst));
        assert_eq!(d.kind, "MemoryLimitExceeded", "{burst}: {d}");
    }
    assert_same(
        &value(&rt_heap.execute(
            "return JSON.parse('{' + '\"a\":[],'.repeat(10000) + '\"a\":1}').a;",
        )),
        &json!(1.0),
    );
}
