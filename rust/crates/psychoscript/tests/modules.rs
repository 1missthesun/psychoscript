#![cfg(feature = "compiler")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use psychoscript::{
    Clock, CompileOptions, CompiledModule, Data, DiagnosticKind, HostError, HostFunction,
    HostValue, Limits, ProgramOptions, RunOutcome, Runtime, from_bytes, to_bytes,
};

#[test]
fn precompiled_module_runs_in_multiple_sessions_across_threads() {
    let rt = Runtime::make();
    let module: CompiledModule = rt
        .compile_module(
            r#"
            let count = 0;
            const big = 9007199254740993n;
            const map = new Map([["k", 7]]);
            const re = /^hi-(\d+)$/;
            function tag(parts, v) {
                return parts.raw[0] + ":" + v + ":" + parts.raw[1];
            }
            function step(delta) {
                count += delta;
                const m = re.exec("hi-" + count);
                return {
                    count,
                    bigStr: big.toString(),
                    fromMap: map.get("k"),
                    matched: m ? Number(m[1]) : -1,
                    tagged: tag`pre${count}post`,
                };
            }
            return { step };
            "#,
            "counter.js",
        )
        .expect("compile_module");

    assert_eq!(module.name(), "counter.js");
    assert!(module.code().contains("function step"));

    // Run the exact same Arc-backed CompiledModule in two independent Sessions on two threads
    // without recompiling.
    let m1 = module.clone();
    let m2 = module.clone();

    let h1 = std::thread::spawn(move || {
        let m = m1.clone();
        let rt = Runtime::make().globals(move |_| {
            let m = m.clone();
            vec![(
                "loadCounter",
                HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&m))),
            )]
        });
        let (mut sess, init) = rt.session(
            "const c = loadCounter(); return { step: (d) => c.step(d) };",
            &ProgramOptions::new(),
        );
        init.json().expect("session 1 init");
        let r1 = sess
            .call("step", &[Data::from(serde_json::json!(3))])
            .json()
            .expect("step 1");
        let r2 = sess
            .call("step", &[Data::from(serde_json::json!(4))])
            .json()
            .expect("step 2");
        (r1, r2)
    });

    let h2 = std::thread::spawn(move || {
        let m = m2.clone();
        let rt = Runtime::make().globals(move |_| {
            let m = m.clone();
            vec![(
                "loadCounter",
                HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&m))),
            )]
        });
        let (mut sess, init) = rt.session(
            "const c = loadCounter(); return { step: (d) => c.step(d) };",
            &ProgramOptions::new(),
        );
        init.json().expect("session 2 init");
        // Independent state: starts at 0, not polluted by thread 1.
        sess.call("step", &[Data::from(serde_json::json!(10))])
            .json()
            .expect("step")
    });

    let (r1, r2) = h1.join().expect("thread 1");
    assert_eq!(r1["count"], serde_json::json!(3));
    assert_eq!(
        r2,
        serde_json::json!({
            "count": 7,
            "bigStr": "9007199254740993",
            "fromMap": 7,
            "matched": 7,
            "tagged": "pre:7:post",
        })
    );
    assert_eq!(h2.join().expect("thread 2")["count"], serde_json::json!(10));

    // Also verify Session::eval_compiled directly returns the module's JSON value.
    let pure_mod = rt
        .compile_module("const x = 19 + 23; return { answer: x };", "pure.js")
        .expect("compile pure.js");
    let (mut sess, init) = rt.session("return {};", &ProgramOptions::new());
    init.json().expect("session init");
    assert_eq!(
        sess.eval_compiled(&pure_mod)
            .json()
            .expect("Session::eval_compiled"),
        serde_json::json!({ "answer": 42 })
    );
}

#[test]
fn multi_file_require_chain_stack_traces_and_function_to_string() {
    let compiler_rt = Runtime::make();

    let leaf_src = "\
function greet(name) { return 'hi ' + name; }
function failInLeaf() {
    throw new Error('boom from leaf');
}
function typeErrorInLeaf() {
    const x = null;
    return x.missing;
}
return { greet, failInLeaf, typeErrorInLeaf };
";

    let helper_src = "\
const leaf = require('leaf.js');
function callLeaf() {
    return leaf.failInLeaf();
}
function callTypeError() {
    return leaf.typeErrorInLeaf();
}
function helperFn(a, b) { return a + b; }
return { callLeaf, callTypeError, helperFn, greet: leaf.greet };
";

    let init_src = "\
function runChain() {
    const helper = require('helper.js');
    try {
        helper.callLeaf();
    } catch (e) {
        return e.stack;
    }
}
function runUncaught() {
    const helper = require('helper.js');
    return helper.callLeaf();
}
function runVmTypeError() {
    const helper = require('helper.js');
    try {
        helper.callTypeError();
    } catch (e) {
        return e.stack;
    }
}
function runUncaughtTypeError() {
    const helper = require('helper.js');
    return helper.callTypeError();
}
function inspectSources() {
    const helper = require('helper.js');
    return [helper.helperFn.toString(), helper.greet.toString()];
}
return { runChain, runUncaught, runVmTypeError, runUncaughtTypeError, inspectSources };
";

    let leaf_mod = compiler_rt
        .compile_module(leaf_src, "leaf.js")
        .expect("compile leaf");
    let helper_mod = compiler_rt
        .compile_module(helper_src, "helper.js")
        .expect("compile helper");
    let init_prog = compiler_rt.compile(init_src).expect("compile init");

    let registry: Arc<HashMap<String, CompiledModule>> = Arc::new(HashMap::from([
        ("leaf.js".to_owned(), leaf_mod),
        ("helper.js".to_owned(), helper_mod),
    ]));
    let require_calls = Arc::new(Mutex::new(Vec::<String>::new()));

    let rt = Runtime::make().globals({
        let reg = registry.clone();
        let calls = require_calls.clone();
        move |_| {
            let reg = reg.clone();
            let calls = calls.clone();
            vec![(
                "require",
                HostValue::Function(HostFunction::direct(move |ctx, args| {
                    let Some(spec) = ctx.text(args.get(0)).map(|s| s.into_owned()) else {
                        return Err(ctx.type_error("require expects a string"));
                    };
                    calls.lock().unwrap().push(spec.clone());
                    let Some(module) = reg.get(&spec) else {
                        return Err(ctx.error(&format!("module not found: {spec}")));
                    };
                    ctx.eval_compiled(module)
                })),
            )]
        }
    });

    let (mut sess, init) = rt.session(&init_prog, &ProgramOptions::new());
    init.json().expect("start session");

    // 1. Caught Error.stack contains exact leaf.js, helper.js, and <program> frames.
    let stack = sess
        .call("runChain", &[])
        .json()
        .expect("runChain")
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        stack.contains("Error: boom from leaf"),
        "missing error header: {stack}"
    );
    assert!(
        stack.contains("at failInLeaf (leaf.js:3:11)"),
        "missing leaf frame with exact line:col: {stack}"
    );
    assert!(
        stack.contains("at callLeaf (helper.js:3:12)"),
        "missing helper frame with exact line:col: {stack}"
    );
    assert!(
        stack.contains("at runChain (<program>:4:9)"),
        "missing program frame with exact line:col: {stack}"
    );

    // Confirm custom require was called for both helper.js and leaf.js (never clobbered).
    assert_eq!(*require_calls.lock().unwrap(), vec!["helper.js", "leaf.js"]);

    // 2. Uncaught Error bubbles into Outcome Diagnostic with exact frames and leaf.js location.
    let diag = sess
        .call("runUncaught", &[])
        .result
        .expect_err("expected uncaught error");
    let msg = diag.message_lossy();
    assert!(msg.contains("at failInLeaf (leaf.js:3:11)"), "msg: {msg}");
    assert!(msg.contains("at callLeaf (helper.js:3:12)"), "msg: {msg}");
    assert_eq!(diag.location, Some((3, 11)));

    // 3. VM-thrown TypeError inside leaf.js resolves exact leaf.js & helper.js frames + location.
    let te_stack = sess
        .call("runVmTypeError", &[])
        .json()
        .expect("runVmTypeError")
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        te_stack.contains("at typeErrorInLeaf (leaf.js:7:"),
        "missing VM TypeError leaf frame: {te_stack}"
    );
    assert!(
        te_stack.contains("at callTypeError (helper.js:6:"),
        "missing VM TypeError helper frame: {te_stack}"
    );

    let te_diag = sess
        .call("runUncaughtTypeError", &[])
        .result
        .expect_err("expected uncaught TypeError");
    assert_eq!(te_diag.location.map(|(l, _)| l), Some(7));

    // 4. Function.prototype.toString() slices each sub-module's own source text accurately.
    let sources = sess
        .call("inspectSources", &[])
        .json()
        .expect("inspectSources");
    assert_eq!(
        sources,
        serde_json::json!([
            "function helperFn(a, b) { return a + b; }",
            "function greet(name) { return 'hi ' + name; }"
        ])
    );
}

#[test]
fn eval_module_gc_safety_and_source_limits() {
    let rt = Runtime::make().globals(|_| {
        vec![(
            "loadDynamic",
            HostValue::Function(HostFunction::direct(|ctx, _| {
                ctx.eval_module(
                    r#"
                    const obj = { uniqueDynamicPropName: "hello-dynamic-gc" };
                    function readIt() {
                        return obj.uniqueDynamicPropName;
                    }
                    return { readIt };
                    "#,
                    "dynamic.js",
                )
            })),
        )]
    });

    let (mut sess, init) = rt.session(
        r#"
        const mod = loadDynamic();
        function churnAndRead() {
            let junk = [];
            for (let i = 0; i < 2000; i++) junk.push({ k: "tmp" + i });
            return mod.readIt();
        }
        return { churnAndRead };
        "#,
        &ProgramOptions::new(),
    );
    init.json().expect("session init");

    for _ in 0..3 {
        let v = sess
            .call("churnAndRead", &[])
            .json()
            .expect("call after GC");
        assert_eq!(v, serde_json::json!("hello-dynamic-gc"));
    }

    assert_eq!(
        sess.eval_module("return 6 * 7;", "direct.js")
            .json()
            .expect("Session::eval_module"),
        serde_json::json!(42)
    );
    let parse_err = sess
        .eval_module("const = ;", "bad_syntax.js")
        .result
        .expect_err("expected syntax error");
    assert_eq!(parse_err.kind, DiagnosticKind::ParseError);
    assert!(
        parse_err.message_lossy().contains("bad_syntax.js:"),
        "expected bad_syntax.js in compile diagnostic: {}",
        parse_err.message_lossy()
    );
    assert_eq!(
        sess.call("churnAndRead", &[])
            .json()
            .expect("session still healthy"),
        serde_json::json!("hello-dynamic-gc")
    );

    let err = rt
        .compile_module("const x = await Promise.resolve(1); return x;", "bad.js")
        .expect_err("top-level await must fail in sync module");
    assert_eq!(err.kind, DiagnosticKind::ParseError);

    let err = rt
        .compile_module("for await (const x of []) {} return 1;", "bad_for.js")
        .expect_err("top-level for-await must fail in sync module");
    assert_eq!(err.kind, DiagnosticKind::ParseError);

    // Limits::max_source_bytes applies to compile_module, Session::eval_module, and HostCtx::eval_module.
    let tight_rt = Runtime::make()
        .limits(Limits {
            max_source_bytes: Some(32),
            ..Default::default()
        })
        .globals(|_| {
            vec![(
                "loadBig",
                HostValue::Function(HostFunction::direct(|ctx, _| {
                    ctx.eval_module(
                        "const x = 'this source is definitely longer than 32 bytes'; return x;",
                        "too_big.js",
                    )
                })),
            )]
        });
    let too_big = tight_rt
        .compile_module(
            "const x = 'this source is definitely longer than 32 bytes'; return x;",
            "too_big.js",
        )
        .expect_err("compile_module must enforce Limits::max_source_bytes");
    assert_eq!(too_big.kind, DiagnosticKind::ParseError);

    let (mut tight_sess, init) =
        tight_rt.session("return { go: () => loadBig() };", &ProgramOptions::new());
    init.json().expect("tight session init");
    let sess_err = tight_sess
        .eval_module(
            "const x = 'this source is definitely longer than 32 bytes'; return x;",
            "too_big.js",
        )
        .result
        .expect_err("Session::eval_module must enforce Limits::max_source_bytes");
    assert_eq!(sess_err.kind, DiagnosticKind::ParseError);

    let host_err = tight_sess
        .call("go", &[])
        .result
        .expect_err("HostCtx::eval_module must enforce Limits::max_source_bytes");
    assert!(
        host_err.message_lossy().contains("32 bytes"),
        "expected source limit error, got: {}",
        host_err.message_lossy()
    );

    // Larger Limits::max_source_bytes allows compiling >256 KiB modules.
    let huge_rt = Runtime::make().limits(Limits {
        max_source_bytes: Some(512 * 1024),
        ..Default::default()
    });
    let huge = format!(
        "const pad = '{}'; return pad.length;",
        "a".repeat(260 * 1024)
    );
    assert!(
        rt.compile_module(&huge, "huge.js").is_err(),
        "default 256 KiB cap must reject >256 KiB module"
    );
    let huge_mod = huge_rt
        .compile_module(&huge, "huge.js")
        .expect("custom max_source_bytes should accept >256 KiB module");
    let (mut huge_sess, init) = huge_rt.session("return {};", &ProgramOptions::new());
    init.json().expect("huge session init");
    assert_eq!(
        huge_sess
            .eval_compiled(&huge_mod)
            .json()
            .expect("eval large module"),
        serde_json::json!(260 * 1024)
    );
}

#[test]
fn load_module_preserves_custom_globals_under_lazy_builtins_and_gc_stress() {
    let compiler_rt = Runtime::make();
    let mod_compiled = compiler_rt
        .compile_module(
            r#"
            const u = new URL("https://example.com/a?b=1");
            const bytes = new Uint8Array([1, 2, 3]);
            const s = new Set([10, 20]);
            function check() {
                return {
                    consoleTag: console.tag,
                    mapTag: Map.tag,
                    urlHost: u.hostname,
                    bytesLen: bytes.length,
                    setSize: s.size,
                };
            }
            return { check };
            "#,
            "lazy_globals.js",
        )
        .expect("compile lazy_globals");

    let rt = Runtime::make().globals({
        let m = mod_compiled.clone();
        move |_| {
            let m = m.clone();
            vec![
                (
                    "console",
                    HostValue::object([("tag", HostValue::from("custom-console"))]),
                ),
                (
                    "Map",
                    HostValue::object([("tag", HostValue::from("custom-map"))]),
                ),
                (
                    "loadLazy",
                    HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&m))),
                ),
            ]
        }
    });

    let (mut sess, init) = rt.session(
        "const initTag = console.tag; const mod = loadLazy(); return { check: () => ({ initTag, ...mod.check() }) };",
        &ProgramOptions::new(),
    );
    init.json().expect("session init");

    let res = sess.call("check", &[]).json().expect("check");
    assert_eq!(
        res,
        serde_json::json!({
            "initTag": "custom-console",
            "consoleTag": "custom-console",
            "mapTag": "custom-map",
            "urlHost": "example.com",
            "bytesLen": 3,
            "setSize": 2,
        })
    );
}

#[test]
fn host_ctx_eval_module_syntax_error_has_single_prefix_and_host_call_reports_module_location() {
    let seen_loc: Arc<Mutex<Option<(u32, u32)>>> = Arc::new(Mutex::new(None));
    let caller_mod = Runtime::make()
        .compile_module(
            "\
function invokeHost() {
    const padding = 1;
    hostFail();
}
return { invokeHost };
",
            "caller.js",
        )
        .expect("compile caller.js");

    let rt = Runtime::make().globals({
        let seen_loc = seen_loc.clone();
        let caller_mod = caller_mod.clone();
        move |_| {
            let seen_loc = seen_loc.clone();
            let caller_mod = caller_mod.clone();
            vec![
                (
                    "hostFail",
                    HostValue::Function(HostFunction::new(move |_args, call| {
                        *seen_loc.lock().unwrap() = call.location();
                        Err(HostError::located("TypeError", "bad host input"))
                    })),
                ),
                (
                    "loadBroken",
                    HostValue::Function(HostFunction::direct(|ctx, _| {
                        ctx.eval_module("const = ;", "broken.js")
                    })),
                ),
                (
                    "loadCaller",
                    HostValue::Function(HostFunction::direct(move |ctx, _| {
                        ctx.eval_compiled(&caller_mod)
                    })),
                ),
            ]
        }
    });

    let (mut sess, init) = rt.session(
        "const caller = loadCaller(); return { broken: () => loadBroken(), invoke: () => caller.invokeHost() };",
        &ProgramOptions::new(),
    );
    init.json().expect("session init");

    let syntax_err = sess
        .call("broken", &[])
        .result
        .expect_err("expected syntax error");
    let syntax_msg = syntax_err.message_lossy();
    assert!(
        syntax_msg.starts_with("SyntaxError: "),
        "expected SyntaxError header, got: {syntax_msg}"
    );
    assert!(
        !syntax_msg.contains("SyntaxError: SyntaxError:"),
        "must not double-prefix SyntaxError: {syntax_msg}"
    );

    let host_err = sess
        .call("invoke", &[])
        .result
        .expect_err("expected located host error");
    assert_eq!(*seen_loc.lock().unwrap(), Some((3, 5)));
    assert_eq!(host_err.location, Some((3, 5)));
    let host_msg = host_err.message_lossy();
    assert!(
        host_msg.contains("caller.js:3:5"),
        "expected caller.js:3:5 in host error stack, got: {host_msg}"
    );
}

// ---------- Durability & snapshot tests ----------

#[test]
fn session_save_restore_preserves_multiple_modules_state_to_string_and_stacks() {
    let math_src = "\
let acc = 10;
const big = 9007199254740993n;
const re = /^val-(\\d+)$/;
const seen = new Map();
function tag(parts, v) { return parts.raw[0] + '=' + v; }
function add(n) {
    acc += n;
    seen.set(acc, re.exec('val-' + acc)[1]);
    return {
        acc,
        big: (big + BigInt(acc)).toString(),
        tagged: tag`total${acc}`,
        fromMap: seen.get(acc),
        rawTemplate: tag`same${0}`,
    };
}
function boom() {
    throw new Error('math boom');
}
function vmFail() {
    const z = null;
    return z.prop;
}
function throwString() {
    throw 'plain-module-throw';
}
function hostCall() {
    return hostFail();
}
function describeAdd() { return add.toString(); }
return { add, boom, vmFail, throwString, hostCall, describeAdd };
";

    let wrapper_src = "\
const math = loadMath();
function callBoom() {
    return math.boom();
}
function callVmFail() {
    return math.vmFail();
}
function callHost() {
    return math.hostCall();
}
function wrapperFn(x) { return x * 2; }
return { math, callBoom, callVmFail, callHost, wrapperFn };
";

    let make_runtime = |seen_loc: Arc<Mutex<Option<(u32, u32)>>>| {
        let math_mod = Runtime::make()
            .compile_module(math_src, "math.js")
            .expect("compile math.js");
        let wrapper_mod = Runtime::make()
            .compile_module(wrapper_src, "wrapper.js")
            .expect("compile wrapper.js");
        Runtime::make().globals(move |_| {
            let math_mod = math_mod.clone();
            let wrapper_mod = wrapper_mod.clone();
            let seen_loc = seen_loc.clone();
            vec![
                (
                    "loadMath",
                    HostValue::Function(HostFunction::direct(move |ctx, _| {
                        ctx.eval_compiled(&math_mod)
                    })),
                ),
                (
                    "loadWrapper",
                    HostValue::Function(HostFunction::direct(move |ctx, _| {
                        ctx.eval_compiled(&wrapper_mod)
                    })),
                ),
                (
                    "loadDynamic",
                    HostValue::Function(HostFunction::direct(|ctx, _| {
                        ctx.eval_module(
                            "function dynFn() { return 'from-dyn'; }\nfunction dynFail() {\n    throw new Error('dyn boom');\n}\nreturn { dynFn, dynFail };",
                            "dyn.js",
                        )
                    })),
                ),
                (
                    "hostFail",
                    HostValue::Function(HostFunction::new(move |_args, call| {
                        *seen_loc.lock().unwrap() = call.location();
                        Err(HostError::located("RangeError", "host boom"))
                    })),
                ),
                ("sharedBox", HostValue::object([] as [(&str, HostValue); 0])),
            ]
        })
    };

    let seen_loc_1 = Arc::new(Mutex::new(None));
    let rt1 = make_runtime(seen_loc_1);

    let (mut sess1, init) = rt1.session(
        r#"
        const w = loadWrapper();
        const d = loadDynamic();
        let savedErr = null;
        try {
            w.callVmFail();
        } catch (e) {
            savedErr = e;
        }
        return {
            add: (n) => w.math.add(n),
            boom: () => w.callBoom(),
            vmFail: () => w.callVmFail(),
            throwString: () => w.math.throwString(),
            hostCall: () => w.callHost(),
            rethrowSaved: () => { throw savedErr; },
            dynFail: () => d.dynFail(),
            sources: () => [w.wrapperFn.toString(), d.dynFn.toString(), w.math.describeAdd()],
            fromDirect: () => sharedBox.directHelper(),
            directFail: () => sharedBox.directFail(),
        };
        "#,
        &ProgramOptions::new(),
    );
    init.json().expect("session init");

    // Also evaluate modules directly via Session::eval_compiled and Session::eval_module.
    let helper_mod = rt1
        .compile_module(
            "sharedBox.directHelper = function directHelper() { return 'direct-ok'; };
sharedBox.directFail = function directFail() {
    throw new Error('direct-boom');
};
return 123;",
            "direct_mod.js",
        )
        .expect("compile direct_mod.js");
    assert_eq!(
        sess1
            .eval_compiled(&helper_mod)
            .json()
            .expect("eval_compiled"),
        serde_json::json!(123)
    );
    assert_eq!(
        sess1
            .eval_module("return 'inline-mod-ok';", "inline_mod.js")
            .json()
            .expect("eval_module"),
        serde_json::json!("inline-mod-ok")
    );

    let first = sess1
        .call("add", &[Data::from(serde_json::json!(5))])
        .json()
        .expect("first add");
    assert_eq!(first["acc"], serde_json::json!(15));
    assert_eq!(first["big"], serde_json::json!("9007199254741008"));

    // Save -> serialize to bytes -> deserialize -> restore into a completely fresh Runtime!
    let snap1 = sess1.save().expect("save session 1");
    let bytes1 = to_bytes(&snap1);
    let decoded1 = from_bytes(&bytes1).expect("from_bytes 1");

    let seen_loc_2 = Arc::new(Mutex::new(None));
    let rt2 = make_runtime(seen_loc_2.clone());
    let mut sess2 = rt2
        .restore_session(&decoded1)
        .expect("restore_session in fresh Runtime");

    // 1. State, BigInt consts, RegExp, Map, tagged templates all work after restore.
    let second = sess2
        .call("add", &[Data::from(serde_json::json!(7))])
        .json()
        .expect("second add after restore");
    assert_eq!(
        second,
        serde_json::json!({
            "acc": 22,
            "big": "9007199254741015",
            "tagged": "total=22",
            "fromMap": "22",
            "rawTemplate": "same=0",
        })
    );
    assert_eq!(
        sess2.call("fromDirect", &[]).json().expect("directHelper"),
        serde_json::json!("direct-ok")
    );
    let direct_diag = sess2
        .call("directFail", &[])
        .result
        .expect_err("expected directFail after restore");
    assert!(
        direct_diag
            .message_lossy()
            .contains("at directFail (direct_mod.js:3:11)"),
        "expected direct_mod.js:3:11 after restore, got: {}",
        direct_diag.message_lossy()
    );

    // 2. Function.prototype.toString() works for every restored module.
    let sources = sess2.call("sources", &[]).json().expect("sources");
    assert_eq!(
        sources[0],
        serde_json::json!("function wrapperFn(x) { return x * 2; }")
    );
    assert_eq!(
        sources[1],
        serde_json::json!("function dynFn() { return 'from-dyn'; }")
    );
    assert!(
        sources[2]
            .as_str()
            .unwrap()
            .starts_with("function add(n) {"),
        "unexpected math.add toString: {}",
        sources[2]
    );

    // 3. Thrown Error after restore reports exact multi-module file:line:col stack trace.
    let boom_diag = sess2
        .call("boom", &[])
        .result
        .expect_err("expected boom after restore");
    let boom_msg = boom_diag.message_lossy();
    assert!(
        boom_msg.contains("at boom (math.js:18:11)"),
        "expected math.js:18:11 after restore, got: {boom_msg}"
    );
    assert!(
        boom_msg.contains("at callBoom (wrapper.js:3:12)"),
        "expected wrapper.js:3:12 after restore, got: {boom_msg}"
    );
    assert_eq!(boom_diag.location, Some((18, 11)));

    // 4. VM-thrown TypeError after restore reports math.js + wrapper.js stack & location.
    let vm_diag = sess2
        .call("vmFail", &[])
        .result
        .expect_err("expected vmFail after restore");
    let vm_msg = vm_diag.message_lossy();
    assert!(
        vm_msg.contains("at vmFail (math.js:22:"),
        "expected math.js:22 after restore, got: {vm_msg}"
    );
    assert!(
        vm_msg.contains("at callVmFail (wrapper.js:6:"),
        "expected wrapper.js:6 after restore, got: {vm_msg}"
    );
    assert_eq!(vm_diag.location.map(|(l, _)| l), Some(22));

    // 5. Non-Error throw inside restored module reports math.js stack & location.
    let str_diag = sess2
        .call("throwString", &[])
        .result
        .expect_err("expected string throw after restore");
    let str_msg = str_diag.message_lossy();
    assert!(
        str_msg.contains("at throwString (math.js:25:"),
        "expected math.js:25 for string throw after restore, got: {str_msg}"
    );
    assert_eq!(str_diag.location.map(|(l, _)| l), Some(25));

    // 6. HostError::located inside restored module reports math.js location & Call::location().
    let host_diag = sess2
        .call("hostCall", &[])
        .result
        .expect_err("expected host error after restore");
    assert_eq!(*seen_loc_2.lock().unwrap(), Some((28, 12)));
    assert_eq!(host_diag.location, Some((28, 12)));
    let host_msg = host_diag.message_lossy();
    assert!(
        host_msg.contains("at hostCall (math.js:28:12)"),
        "expected math.js:28:12 after restore, got: {host_msg}"
    );
    assert!(
        host_msg.contains("at callHost (wrapper.js:9:12)"),
        "expected wrapper.js:9:12 after restore, got: {host_msg}"
    );

    // 7. Error caught BEFORE save and rethrown AFTER restore keeps its math.js Failure.source & trace.
    let saved_diag = sess2
        .call("rethrowSaved", &[])
        .result
        .expect_err("expected rethrown saved error");
    let saved_msg = saved_diag.message_lossy();
    assert!(
        saved_msg.contains("at vmFail (math.js:22:"),
        "expected math.js:22 on rethrown pre-save error, got: {saved_msg}"
    );
    assert_eq!(saved_diag.location.map(|(l, _)| l), Some(22));

    // 8. Dynamically compiled module (dyn.js) also keeps its stack traces after restore.
    let dyn_diag = sess2
        .call("dynFail", &[])
        .result
        .expect_err("expected dynFail after restore");
    assert!(
        dyn_diag
            .message_lossy()
            .contains("at dynFail (dyn.js:3:11)"),
        "expected dyn.js:3:11 after restore, got: {}",
        dyn_diag.message_lossy()
    );

    // 9. Second save -> bytes -> restore cycle works identically.
    let snap2 = sess2.save().expect("save session 2");
    let bytes2 = to_bytes(&snap2);
    let decoded2 = from_bytes(&bytes2).expect("from_bytes 2");
    let rt3 = make_runtime(Arc::new(Mutex::new(None)));
    let mut sess3 = rt3
        .restore_session(&decoded2)
        .expect("restore_session cycle 2");
    let third = sess3
        .call("add", &[Data::from(serde_json::json!(8))])
        .json()
        .expect("third add after second restore");
    assert_eq!(third["acc"], serde_json::json!(30));
    assert_eq!(third["big"], serde_json::json!("9007199254741023"));
}

#[test]
fn session_save_restore_with_interleaved_array_from_async_and_modules() {
    let mod_a = Runtime::make()
        .compile_module(
            "function fnA() { return 'A'; }\nfunction errA() { throw new Error('err-a'); }\nreturn { fnA, errA };",
            "mod_a.js",
        )
        .expect("compile mod_a");
    let mod_b = Runtime::make()
        .compile_module(
            "function fnB() { return 'B'; }\nfunction errB() { throw new Error('err-b'); }\nreturn { fnB, errB };",
            "mod_b.js",
        )
        .expect("compile mod_b");

    let make_rt = || {
        let a = mod_a.clone();
        let b = mod_b.clone();
        Runtime::make().globals(move |_| {
            let a = a.clone();
            let b = b.clone();
            vec![
                (
                    "loadA",
                    HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&a))),
                ),
                (
                    "loadB",
                    HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&b))),
                ),
            ]
        })
    };

    let rt1 = make_rt();
    let (sess1, init) = rt1.session(
        r#"
        const a = loadA();
        const mid = await Array.fromAsync([1, 2, 3], (x) => x * 10);
        const b = loadB();
        return {
            check: async () => ({
                a: a.fnA(),
                mid,
                b: b.fnB(),
                again: await Array.fromAsync([4, 5]),
            }),
            errA: () => a.errA(),
            errB: () => b.errB(),
        };
        "#,
        &ProgramOptions::new(),
    );
    init.json().expect("init interleaved");

    let snap = sess1.save().expect("save interleaved");
    let bytes = to_bytes(&snap);
    let decoded = from_bytes(&bytes).expect("from_bytes interleaved");

    let rt2 = make_rt();
    let mut sess2 = rt2.restore_session(&decoded).expect("restore interleaved");

    let out = sess2.call("check", &[]).json().expect("check restored");
    assert_eq!(
        out,
        serde_json::json!({
            "a": "A",
            "mid": [10, 20, 30],
            "b": "B",
            "again": [4, 5],
        })
    );
    let e_a = sess2.call("errA", &[]).result.expect_err("errA");
    assert!(
        e_a.message_lossy().contains("mod_a.js:2:"),
        "expected mod_a.js:2, got: {}",
        e_a.message_lossy()
    );
    let e_b = sess2.call("errB", &[]).result.expect_err("errB");
    assert!(
        e_b.message_lossy().contains("mod_b.js:2:"),
        "expected mod_b.js:2, got: {}",
        e_b.message_lossy()
    );
}

#[test]
fn program_with_loaded_module_suspends_and_resumes_mid_loop() {
    let worker_mod = Runtime::make()
        .compile_module(
            r#"
            function crunch(n) {
                let total = 0;
                for (let i = 0; i < n; i++) {
                    total = (total + i * 3) % 1_000_003;
                }
                return total;
            }
            return { crunch };
            "#,
            "worker.js",
        )
        .expect("compile worker.js");

    let make_rt = || {
        let m = worker_mod.clone();
        Runtime::make().globals(move |_| {
            let m = m.clone();
            vec![(
                "loadWorker",
                HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&m))),
            )]
        })
    };

    let code = "const w = loadWorker(); return w.crunch(1_500_000);";
    let expected = make_rt().execute(code).json().expect("baseline run");

    let rt1 = make_rt();
    let prog = rt1.program(code, &ProgramOptions::new());
    let suspender = prog.suspender();
    let (outcome, answer) = std::thread::scope(|s| {
        let h = s.spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(5));
            suspender.suspend(None)
        });
        (
            prog.run_resumable().expect("run_resumable"),
            h.join().unwrap(),
        )
    });

    let suspended = match outcome {
        RunOutcome::Suspended(s) => s,
        RunOutcome::Done(o) => {
            assert_eq!(o.json().expect("done result"), expected);
            return;
        }
    };
    assert!(matches!(
        answer.expect("suspend answer"),
        RunOutcome::Suspended(_)
    ));

    let bytes = to_bytes(&suspended.state);
    let decoded = from_bytes(&bytes).expect("from_bytes");
    let resumed = make_rt().resume(&decoded).expect("resume in fresh runtime");
    let final_outcome = match resumed.run_resumable().expect("run resumed") {
        RunOutcome::Done(o) => o,
        RunOutcome::Suspended(_) => panic!("unexpected second suspend"),
    };
    assert_eq!(final_outcome.json().expect("resumed result"), expected);
}

#[test]
fn session_eval_compiled_respects_limits_and_roundtrip() {
    // 1. Looping module runs cleanly through Session::eval_compiled (including under PSYCHOSCRIPT_ROUNDTRIP=1).
    let loop_mod = Runtime::make()
        .compile_module(
            r#"
            let sum = 0;
            for (let i = 0; i < 5000; i++) {
                sum += i;
            }
            return sum;
            "#,
            "loop_mod.js",
        )
        .expect("compile loop_mod");
    let (mut sess, init) = Runtime::make().session("return {};", &ProgramOptions::new());
    init.json().expect("init");
    assert_eq!(
        sess.eval_compiled(&loop_mod).json().expect("eval loop_mod"),
        serde_json::json!(12_497_500)
    );

    // 2. timeout_ms (Wall) stops an infinite loop inside Session::eval_compiled.
    let inf_mod = Runtime::make()
        .compile_module("while (true) {}", "inf.js")
        .expect("compile inf.js");
    let wall_rt = Runtime::make().limits(Limits {
        timeout_ms: Some(30),
        clock: Clock::Wall,
        ..Default::default()
    });
    let (mut wall_sess, init) = wall_rt.session("return {};", &ProgramOptions::new());
    init.json().expect("wall init");
    let wall_err = wall_sess
        .eval_compiled(&inf_mod)
        .result
        .expect_err("expected wall timeout");
    assert_eq!(wall_err.kind, DiagnosticKind::TimeoutExceeded);

    // 3. timeout_ms (ThreadCpu) stops an infinite loop inside Session::eval_compiled.
    let cpu_rt = Runtime::make().limits(Limits {
        timeout_ms: Some(30),
        clock: Clock::ThreadCpu,
        ..Default::default()
    });
    let (mut cpu_sess, init) = cpu_rt.session("return {};", &ProgramOptions::new());
    init.json().expect("cpu init");
    let cpu_err = cpu_sess
        .eval_compiled(&inf_mod)
        .result
        .expect_err("expected cpu timeout");
    assert_eq!(cpu_err.kind, DiagnosticKind::TimeoutExceeded);

    // 4. slice_ms stops a long stretch inside Session::eval_compiled.
    let slice_rt = Runtime::make().limits(Limits {
        slice_ms: Some(30),
        ..Default::default()
    });
    let (mut slice_sess, init) = slice_rt.session("return {};", &ProgramOptions::new());
    init.json().expect("slice init");
    let slice_err = slice_sess
        .eval_compiled(&inf_mod)
        .result
        .expect_err("expected slice exceeded");
    assert_eq!(slice_err.kind, DiagnosticKind::SliceExceeded);

    // 5. max_heap_bytes stops runaway allocation inside Session::eval_compiled.
    let mem_mod = Runtime::make()
        .compile_module(
            "const a = []; for (let i = 0; i < 100000; i++) a.push({ x: i, s: 'abcdefghij' + i }); return a.length;",
            "mem.js",
        )
        .expect("compile mem.js");
    let mem_rt = Runtime::make().limits(Limits {
        max_heap_bytes: Some(256 * 1024),
        ..Default::default()
    });
    let (mut mem_sess, init) = mem_rt.session("return {};", &ProgramOptions::new());
    init.json().expect("mem init");
    let mem_err = mem_sess
        .eval_compiled(&mem_mod)
        .result
        .expect_err("expected memory limit");
    assert_eq!(mem_err.kind, DiagnosticKind::MemoryLimitExceeded);
}

#[test]
fn compiled_module_rebases_get_prop_local_atoms_and_roundtrips() {
    // Compile in a fresh runtime so the module's atom IDs for custom keys are low.
    let module = Runtime::make()
        .compile_module(
            r#"
            function readAll(a, b, c) {
                return a.alphaProp + b.betaProp + c.gammaProp + c.computedGetter;
            }
            const proto = {
                get computedGetter() {
                    return this.gammaProp * 2;
                },
            };
            function runBatch(scale) {
                const a = Object.freeze({ alphaProp: 3 * scale, pad: 1 });
                const b = { pad: 9, betaProp: 5 * scale };
                delete b.pad;
                const c = Object.create(proto);
                c.gammaProp = 7 * scale;
                let total = 0;
                for (let i = 0; i < 4; i++) {
                    total += readAll(a, b, c);
                }
                return total;
            }
            return { runBatch };
            "#,
            "get_prop_local_mod.js",
        )
        .expect("compile_module");

    // Load into a separate session whose atom table has many unrelated atoms interned first,
    // forcing `rebase_op` to remap every `Op::GetPropLocal` atom to a different ID.
    let make_rt = || {
        let m = module.clone();
        Runtime::make().globals(move |_| {
            let m = m.clone();
            vec![(
                "loadMod",
                HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&m))),
            )]
        })
    };
    let rt1 = make_rt();
    let (mut sess, init) = rt1.session(
        r#"
        const noise = {
            k0: 0, k1: 1, k2: 2, k3: 3, k4: 4, k5: 5, k6: 6, k7: 7,
            k8: 8, k9: 9, k10: 10, k11: 11, k12: 12, k13: 13, k14: 14, k15: 15,
            zAlpha: 1, zBeta: 2, zGamma: 3,
        };
        const api = loadMod();
        return {
            run: (s) => api.runBatch(s) + noise.k0,
        };
        "#,
        &ProgramOptions::new(),
    );
    init.json().expect("init");
    // (3 + 5 + 7 + 14) * 4 = 116
    assert_eq!(
        sess.call("run", &[Data::from(serde_json::json!(1))])
            .json()
            .expect("call 1"),
        serde_json::json!(116)
    );

    // Snapshot to bytes, restore into a brand new Runtime, and invoke again.
    let snap = sess.save().expect("save");
    let bytes = to_bytes(&snap);
    let decoded = from_bytes(&bytes).expect("from_bytes");
    let mut restored = make_rt()
        .restore_session(&decoded)
        .expect("restore_session");
    assert_eq!(
        restored
            .call("run", &[Data::from(serde_json::json!(2))])
            .json()
            .expect("call after restore"),
        serde_json::json!(232)
    );
}

// ---------- Binary CompiledModule serialization (to_bytes / from_bytes) ----------

#[test]
fn compiled_module_bytes_round_trip_all_js_features() {
    let rich_src = r#"
class Base {
    static tag = "base";
    #unused = 0;
    baseField = 10;
    constructor(x) {
        this.x = x;
    }
    describe() {
        return `Base(${this.x})`;
    }
    get doubled() {
        return this.x * 2;
    }
}

class Derived extends Base {
    extra = 5;
    constructor(x, y) {
        super(x);
        this.y = y;
    }
    describe() {
        return super.describe() + `+Derived(${this.y},${this.extra},${this.baseField})`;
    }
    ['comp_' + 'method'](k) {
        return this.doubled + k;
    }
}

function makeCounter(start) {
    let n = start;
    return function outer(step) {
        return function inner() {
            n += step;
            return n;
        };
    };
}

function* innerGen() {
    yield 10;
    yield 20;
}

function* outerGen() {
    yield 1;
    yield* innerGen();
    yield 30;
}

async function asyncSum(xs) {
    let acc = 0;
    for await (const x of xs) {
        acc += x;
    }
    return acc;
}

function tag(parts, ...vals) {
    return {
        cooked0: parts[0],
        raw0: parts.raw[0],
        vals,
    };
}

function testAll(input) {
    const d = new Derived(3, 4);
    const inc = makeCounter(100)(7);
    const c1 = inc();
    const c2 = inc();

    const genVals = [...outerGen()];
    const bigZero = 0n;
    const bigNeg = -42n;
    const bigLarge = 9007199254740993n;
    const bigHuge = 1234567890123456789012345678901234567890n;

    const negZero = -0.0;
    const pi = 3.141592653589793;

    const loneHi = "\uD800";
    const loneLo = "\uDC00";
    const maxChar = "\u{10FFFF}";
    const surrObj = { ["\uD800k"]: 99 };

    const re = /^item-(\d+)-([a-z]+)$/i;
    const m = re.exec("item-42-ok");

    const { a, b = 2, ...restObj } = { a: 1, c: 3, d: 4 };
    const [head, ...tail] = [10, 20, 30];

    const u8 = new Uint8Array([4, 5, 6]);
    let u8Sum = 0;
    for (let i = 0; i < u8.length; i++) u8Sum += u8[i];

    let tryLog = "";
    try {
        switch (input) {
            case 1:
                tryLog += "one;";
                throw new RangeError("inner");
            default:
                tryLog += "other;";
        }
    } catch (e) {
        tryLog += "caught:" + e.message + ";";
    } finally {
        tryLog += "finally";
    }

    const keys = [];
    for (const k in { p: 1, q: 2 }) keys.push(k);

    const opt = ({ nested: { v: 77 } })?.nested?.v ?? 0;
    const optMiss = (null)?.nested?.v ?? 88;

    const tpl = tag`hello\n${42}world`;
    const badEsc = tag`\unicode${9}`;

    // Exercise GetPropLocal, AddI..DivI, AddMulLocals..Dot2Locals, ForLoopLt/Le, LocalStore imm ops.
    let accLt = 0;
    const lim = 5;
    for (let i = 0; i < lim; i++) {
        let p = i + 3;
        let q = p - 1;
        let r = q * 2;
        let s = r / 2;
        let lin = (p * q) + (r * s) + (p + q * r) + (p * q - r);
        accLt += lin;
    }
    let accLe = 0;
    for (let j = 0; j <= lim; j++) accLe += j;
    const propHolder = { alpha: 11, beta: 22 };
    const propSum = propHolder.alpha + propHolder.beta;

    return {
        desc: d.describe(),
        comp: d.comp_method(1),
        baseTag: Base.tag,
        counts: [c1, c2],
        genVals,
        bigs: [
            bigZero.toString(),
            bigNeg.toString(),
            bigLarge.toString(),
            bigHuge.toString(),
        ],
        isNegZero: Object.is(negZero, -0),
        pi,
        loneHiCode: loneHi.charCodeAt(0),
        loneLoCode: loneLo.charCodeAt(0),
        maxCodePoint: maxChar.codePointAt(0),
        surrProp: surrObj["\uD800k"],
        reMatch: m ? [m[1], m[2]] : null,
        destr: { a, b, restObj, head, tail },
        u8Sum,
        tryLog,
        keys,
        opt,
        optMiss,
        tpl,
        badEscCookedIsUndef: badEsc.cooked0 === undefined,
        badEscRaw: badEsc.raw0,
        superinst: [accLt, accLe, propSum],
    };
}

function boomInRich() {
    throw new Error("rich-boom");
}

function vmFailInRich() {
    const o = null;
    return o.missingProp;
}

function describeFn() { return "fn-body"; }

return { testAll, asyncSum, boomInRich, vmFailInRich, describeFn };
"#;

    let compiler_rt = Runtime::make();
    // Private fields (`#unused`) aren't supported syntax; check if compile_module compiles cleanly without it.
    let rich_src = rich_src.replace("    #unused = 0;\n", "");
    let compiled = compiler_rt
        .compile_module(&rich_src, "rich_module.js")
        .expect("compile rich_module.js");

    let bytes = compiled.to_bytes();
    let decoded = CompiledModule::from_bytes(&bytes).expect("from_bytes rich_module.js");

    assert_eq!(decoded.name(), "rich_module.js");
    assert_eq!(decoded.code(), compiled.code());
    // Canonical deterministic encoding: re-encoding decoded bytes matches bit-for-bit.
    assert_eq!(decoded.to_bytes(), bytes);

    // Run both original and decoded modules in independent sessions (across threads too) and compare.
    let run_mod = |m: CompiledModule| {
        let rt = Runtime::make().globals(move |_| {
            let m = m.clone();
            vec![(
                "loadRich",
                HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&m))),
            )]
        });
        let (mut sess, init) = rt.session(
            r#"
            const r = loadRich();
            return {
                testAll: (x) => r.testAll(x),
                asyncSum: () => r.asyncSum([1, 2, 3, 4]),
                boom: () => r.boomInRich(),
                vmFail: () => r.vmFailInRich(),
                toStr: () => r.describeFn.toString(),
            };
            "#,
            &ProgramOptions::new(),
        );
        init.json().expect("init");
        let all = sess
            .call("testAll", &[Data::from(serde_json::json!(1))])
            .json()
            .expect("testAll");
        let asum = sess.call("asyncSum", &[]).json().expect("asyncSum");
        let boom_err = sess.call("boom", &[]).result.expect_err("boom");
        let vm_err = sess.call("vmFail", &[]).result.expect_err("vmFail");
        let to_str = sess.call("toStr", &[]).json().expect("toStr");
        (all, asum, boom_err, vm_err, to_str)
    };

    let (orig_all, orig_asum, orig_boom, orig_vm, orig_tostr) = run_mod(compiled);
    let dec_clone = decoded.clone();
    let (dec_all, dec_asum, dec_boom, dec_vm, dec_tostr) =
        std::thread::spawn(move || run_mod(dec_clone))
            .join()
            .expect("thread");

    assert_eq!(dec_all, orig_all);
    assert_eq!(dec_asum, orig_asum);
    assert_eq!(dec_asum, serde_json::json!(10));
    assert_eq!(dec_tostr, orig_tostr);
    assert_eq!(
        dec_tostr,
        serde_json::json!("function describeFn() { return \"fn-body\"; }")
    );
    assert_eq!(dec_boom.location, orig_boom.location);
    assert_eq!(dec_boom.message_lossy(), orig_boom.message_lossy());
    assert!(
        dec_boom
            .message_lossy()
            .contains("at boomInRich (rich_module.js:")
    );
    assert_eq!(dec_vm.location, orig_vm.location);
    assert_eq!(dec_vm.message_lossy(), orig_vm.message_lossy());
    assert!(
        dec_vm
            .message_lossy()
            .contains("at vmFailInRich (rich_module.js:")
    );

    assert_eq!(dec_all["isNegZero"], serde_json::json!(true));
    assert_eq!(dec_all["loneHiCode"], serde_json::json!(0xD800));
    assert_eq!(dec_all["loneLoCode"], serde_json::json!(0xDC00));
    assert_eq!(dec_all["maxCodePoint"], serde_json::json!(0x10FFFF));
    assert_eq!(dec_all["surrProp"], serde_json::json!(99));
    assert_eq!(dec_all["badEscCookedIsUndef"], serde_json::json!(true));
    assert_eq!(dec_all["badEscRaw"], serde_json::json!("\\unicode"));
}

#[test]
fn compiled_module_from_bytes_durable_session_and_suspend_resume() {
    let mod_bytes = Runtime::make()
        .compile_module(
            r#"
            let total = 100;
            const big = 9007199254740993n;
            function step(delta) {
                total += delta;
                return { total, big: (big + BigInt(total)).toString() };
            }
            function crunch(n) {
                let s = 0;
                for (let i = 0; i < n; i++) s = (s + i * 3) % 1_000_003;
                return s;
            }
            function failHere() {
                throw new Error("from-bytes-boom");
            }
            return { step, crunch, failHere };
            "#,
            "durable_psbc.js",
        )
        .expect("compile durable_psbc.js")
        .to_bytes();

    let make_rt = || {
        let m = CompiledModule::from_bytes(&mod_bytes).expect("from_bytes");
        Runtime::make().globals(move |_| {
            let m = m.clone();
            vec![(
                "loadDurable",
                HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&m))),
            )]
        })
    };

    // 1. Durable Session: load from_bytes module -> call -> save -> to_bytes -> from_bytes -> restore -> call.
    let rt1 = make_rt();
    let (mut sess1, init) = rt1.session(
        r#"
        const d = loadDurable();
        return {
            step: (n) => d.step(n),
            fail: () => d.failHere(),
            src: () => d.step.toString(),
        };
        "#,
        &ProgramOptions::new(),
    );
    init.json().expect("sess1 init");
    assert_eq!(
        sess1
            .call("step", &[Data::from(serde_json::json!(25))])
            .json()
            .expect("step 1"),
        serde_json::json!({ "total": 125, "big": "9007199254741118" })
    );

    let snap_bytes = to_bytes(&sess1.save().expect("save sess1"));
    let restored_snap = from_bytes(&snap_bytes).expect("from_bytes snap");

    let rt2 = make_rt();
    let mut sess2 = rt2
        .restore_session(&restored_snap)
        .expect("restore_session");
    assert_eq!(
        sess2
            .call("step", &[Data::from(serde_json::json!(5))])
            .json()
            .expect("step 2 after restore"),
        serde_json::json!({ "total": 130, "big": "9007199254741123" })
    );
    let err = sess2.call("fail", &[]).result.expect_err("fail");
    assert!(
        err.message_lossy()
            .contains("at failHere (durable_psbc.js:"),
        "expected durable_psbc.js stack after restore, got: {}",
        err.message_lossy()
    );
    assert!(
        sess2
            .call("src", &[])
            .json()
            .expect("src")
            .as_str()
            .unwrap()
            .starts_with("function step(delta)"),
        "Function.prototype.toString must survive restore"
    );

    // 2. Suspend / resume mid-loop on a Program that loaded a CompiledModule::from_bytes module.
    let code = "const d = loadDurable(); return d.crunch(1_500_000);";
    let expected = make_rt().execute(code).json().expect("baseline");

    let rt3 = make_rt();
    let prog = rt3.program(code, &ProgramOptions::new());
    let suspender = prog.suspender();
    let (outcome, _answer) = std::thread::scope(|s| {
        let h = s.spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(4));
            suspender.suspend(None)
        });
        (
            prog.run_resumable().expect("run_resumable"),
            h.join().unwrap(),
        )
    });
    if let RunOutcome::Suspended(suspended) = outcome {
        let wire = to_bytes(&suspended.state);
        let resumed = make_rt()
            .resume_bytes(&wire)
            .expect("resume_bytes")
            .run()
            .expect("resumed run")
            .json()
            .expect("resumed json");
        assert_eq!(resumed, expected);
    }
}

fn psbc_fnv64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn psbc_with_checksum(header_prefix: &[u8], payload: &[u8]) -> Vec<u8> {
    assert_eq!(header_prefix.len(), 16);
    let mut buf = Vec::with_capacity(24 + payload.len());
    buf.extend_from_slice(header_prefix);
    buf.extend_from_slice(&psbc_fnv64(payload).to_le_bytes());
    buf.extend_from_slice(payload);
    buf
}

fn push_var_u32(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[test]
fn compiled_module_from_bytes_rejects_untrusted_and_corrupted_input() {
    let valid = Runtime::make()
        .compile_module(
            r#"
            const big = 9007199254740993n;
            function tag(p, v) { return p.raw[0] + v; }
            function add(a, b) {
                const arr = [a, b];
                let s = 0;
                for (let i = 0; i < arr.length; i++) s += arr[i];
                return tag`sum=${s}` + big.toString();
            }
            return { add };
            "#,
            "fuzz_target.js",
        )
        .expect("compile")
        .to_bytes();

    // 1. Every truncated prefix 0..valid.len() must return Err without panicking.
    for len in 0..valid.len() {
        assert!(
            CompiledModule::from_bytes(&valid[..len]).is_err(),
            "truncated prefix of length {len} unexpectedly succeeded"
        );
    }

    // 2. Trailing garbage bytes must fail checksum check.
    let mut trailing = valid.clone();
    trailing.push(0);
    let trail_err = CompiledModule::from_bytes(&trailing).expect_err("trailing byte");
    assert!(trail_err.message().contains("checksum"));

    // 3. Corrupted magic, version, build/format fingerprint, and checksum bytes must all return Err.
    for idx in 0..24 {
        let mut bad = valid.clone();
        bad[idx] ^= 0x01;
        assert!(
            CompiledModule::from_bytes(&bad).is_err(),
            "header byte flip at {idx} unexpectedly succeeded"
        );
    }
    let mut bad_ver = valid.clone();
    bad_ver[4..8].copy_from_slice(&999u32.to_le_bytes());
    let ver_err = CompiledModule::from_bytes(&bad_ver).expect_err("wrong version");
    assert!(ver_err.message().contains("version"));
    assert_eq!(ver_err.to_string(), ver_err.message());

    // 4. Payload 64-bit FNV-1a checksum rejects ANY single-bit flip anywhere in the body.
    for i in 24..valid.len() {
        let mut flipped = valid.clone();
        flipped[i] ^= 0x01;
        let err = CompiledModule::from_bytes(&flipped).expect_err("payload bit flip");
        assert!(
            err.message().contains("checksum"),
            "expected checksum error at byte {i}, got: {}",
            err.message()
        );
    }

    // 5. Valid checksum + hostile/malformed tails exercise structural decoding without OOM/panic.
    let header_prefix = &valid[..16];
    let hostile_tails: [&[u8]; 9] = [
        &[0xff, 0xff, 0xff, 0xff, 0x0f],
        &[0xff, 0xff, 0xff, 0xff, 0xff],
        &[0x01, 0xff],                                     // invalid UTF-8 in name
        &[0x00, 0x01, 0xff],                               // invalid UTF-8 in code
        &[0x00, 0x00, 0x02],                               // invalid bool for the typescript flag
        &[0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0x0f], // huge delta text len
        &[0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0x0f], // huge delta bufs count
        &[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02],       // invalid bool for names_constructor
        &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ], // 0 protos
    ];
    for tail in hostile_tails {
        let buf = psbc_with_checksum(header_prefix, tail);
        assert!(CompiledModule::from_bytes(&buf).is_err());
    }

    // 6. Targeted structural validator tests (each signed with a valid checksum so the validator itself rejects it).
    // Helper to build a minimal single-proto payload with custom consts/bigints/entry flags/nlocals/ops.
    let build_single_proto = |consts_raw: &[u8],
                              bigints_raw: &[u8],
                              nparams: u32,
                              length: u32,
                              nlocals: u32,
                              flags: u8,
                              ops_raw: &[u8],
                              op_count: u32|
     -> Vec<u8> {
        // name="", code="", typescript=false, delta_text="", delta_bufs=0, delta_atoms=0,
        // names_constructor=false
        let mut p = vec![0u8; 7];
        p.extend_from_slice(consts_raw);
        p.extend_from_slice(bigints_raw);
        p.push(0); // globals = 0
        p.push(0); // templates = 0
        p.push(1); // protos = 1
        push_var_u32(&mut p, 4); // name = atom 4 (built-in)
        push_var_u32(&mut p, nparams);
        push_var_u32(&mut p, length);
        push_var_u32(&mut p, nlocals);
        p.push(flags);
        p.push(0); // class = 0
        p.push(0); // text = None
        p.push(0); // captures = 0
        push_var_u32(&mut p, op_count);
        p.extend_from_slice(ops_raw);
        p.extend(std::iter::repeat_n(0u8, op_count as usize));
        p.push(0); // callees = 0
        p.push(0); // sites = 0
        psbc_with_checksum(header_prefix, &p)
    };

    const ENTRY_FLAGS: u8 = 1 << 4; // is_module_entry only

    // Sanity check: valid minimal single-proto module decodes cleanly.
    let ok_ops = [7u8, 140u8]; // Undef, Return
    let ok_mod = build_single_proto(&[0], &[0], 0, 0, 0, ENTRY_FLAGS, &ok_ops, 2);
    assert!(CompiledModule::from_bytes(&ok_mod).is_ok());

    // 6a. Op::NewObject(u32::MAX) must be rejected (prevents reserve_exact OOM abort).
    let mut new_obj_ops = vec![73u8]; // Op::NewObject
    push_var_u32(&mut new_obj_ops, u32::MAX);
    new_obj_ops.push(140u8); // Op::Return
    let err = CompiledModule::from_bytes(&build_single_proto(
        &[0],
        &[0],
        0,
        0,
        0,
        ENTRY_FLAGS,
        &new_obj_ops,
        2,
    ))
    .expect_err("NewObject(u32::MAX)");
    assert!(
        err.message().contains("NewObject"),
        "got: {}",
        err.message()
    );

    // 6b. Op::DelegateCall at code_len - 2 (pc + 2 >= code_len) must be rejected.
    let mut del_ops = vec![152u8]; // Op::DelegateCall(slot=0, flags=0, target=1)
    push_var_u32(&mut del_ops, 0);
    del_ops.push(0);
    push_var_u32(&mut del_ops, 1);
    del_ops.push(140u8); // Op::Return (code_len == 2, pc == 0 -> pc + 2 >= 2)
    let err = CompiledModule::from_bytes(&build_single_proto(
        &[0],
        &[0],
        0,
        0,
        2,
        ENTRY_FLAGS,
        &del_ops,
        2,
    ))
    .expect_err("DelegateCall at code_len - 2");
    assert!(
        err.message().contains("DelegateCall"),
        "got: {}",
        err.message()
    );

    // 6c. GetCell without NewCell, and NewCell overwritten by SetLocal, must both be rejected.
    let get_cell_ops = [19u8, 0u8, 140u8]; // GetCell(0), Return
    let err = CompiledModule::from_bytes(&build_single_proto(
        &[0],
        &[0],
        0,
        0,
        1,
        ENTRY_FLAGS,
        &get_cell_ops,
        2,
    ))
    .expect_err("GetCell without NewCell");
    assert!(err.message().contains("NewCell"), "got: {}", err.message());

    let clobbered_cell_ops = [18u8, 0u8, 7u8, 16u8, 0u8, 19u8, 0u8, 140u8]; // NewCell(0), Undef, SetLocal(0), GetCell(0), Return
    let err = CompiledModule::from_bytes(&build_single_proto(
        &[0],
        &[0],
        0,
        0,
        1,
        ENTRY_FLAGS,
        &clobbered_cell_ops,
        5,
    ))
    .expect_err("NewCell clobbered by SetLocal");
    assert!(err.message().contains("NewCell"), "got: {}", err.message());

    // 6d. Invalid entry proto flags (is_program, is_async, missing is_module_entry, nparams > 0).
    for &(nparams, length, flags) in &[
        (0, 0, ENTRY_FLAGS | (1 << 3)), // is_program = true
        (0, 0, ENTRY_FLAGS | 1),        // is_async = true
        (0, 0, 0),                      // is_module_entry = false
        (1, 0, ENTRY_FLAGS),            // nparams != 0
        (0, 1, ENTRY_FLAGS),            // length != 0
    ] {
        assert!(
            CompiledModule::from_bytes(&build_single_proto(
                &[0],
                &[0],
                nparams,
                length,
                nparams,
                flags,
                &ok_ops,
                2,
            ))
            .is_err(),
            "invalid entry flags ({nparams}, {length}, {flags:#x}) should fail"
        );
    }

    // 6e. Duplicate BigInt const index must be rejected.
    let dup_consts = [1u8, 0u8]; // 1 const: Undef at slot 0
    let dup_bigints = [2u8, 0u8, 0u8, 0u8, 0u8]; // 2 bigints both targeting slot 0
    let err = CompiledModule::from_bytes(&build_single_proto(
        &dup_consts,
        &dup_bigints,
        0,
        0,
        0,
        ENTRY_FLAGS,
        &ok_ops,
        2,
    ))
    .expect_err("duplicate bigint index");
    assert!(err.message().contains("BigInt"), "got: {}", err.message());

    // 6f. Op::LocalStore with non-zero unused high bits must be rejected.
    let mut bad_ls_x = vec![162u8, 0u8]; // LocalStore(LOCAL_OP_ADD, x = 0x0100, y = 0)
    push_var_u32(&mut bad_ls_x, 0x0100);
    push_var_u32(&mut bad_ls_x, 0);
    bad_ls_x.push(140u8);
    let err = CompiledModule::from_bytes(&build_single_proto(
        &[0],
        &[0],
        0,
        0,
        2,
        ENTRY_FLAGS,
        &bad_ls_x,
        2,
    ))
    .expect_err("LocalStore unused x bits");
    assert!(
        err.message().contains("unused bits"),
        "got: {}",
        err.message()
    );

    let mut bad_ls_y = vec![162u8, 4u8]; // LocalStore(LOCAL_OP_GET_ELEM, x = 0, y = 1 << 24)
    push_var_u32(&mut bad_ls_y, 0);
    push_var_u32(&mut bad_ls_y, 1 << 24);
    bad_ls_y.push(140u8);
    let err = CompiledModule::from_bytes(&build_single_proto(
        &[0],
        &[0],
        0,
        0,
        2,
        ENTRY_FLAGS,
        &bad_ls_y,
        2,
    ))
    .expect_err("LocalStore unused y bits");
    assert!(
        err.message().contains("unused bits"),
        "got: {}",
        err.message()
    );

    // 6g. Multi-proto checks: child Capture::Cell without parent NewCell, and invalid child flags.
    let build_two_protos = |parent_ops: &[u8],
                            parent_op_count: u32,
                            child_flags: u8,
                            child_caps: &[u8],
                            child_cap_count: u32|
     -> Vec<u8> {
        // name, code, typescript, delta_text, delta_bufs, delta_atoms, names_constructor, consts,
        // bigints, globals, templates, protos=2
        let mut p = vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
        // proto 0 (entry)
        push_var_u32(&mut p, 4);
        p.extend_from_slice(&[0, 0, 2, ENTRY_FLAGS, 0, 0, 0]); // nparams=0, len=0, nlocals=2, flags, class=0, text=None, caps=0
        push_var_u32(&mut p, parent_op_count);
        p.extend_from_slice(parent_ops);
        p.extend(std::iter::repeat_n(0u8, parent_op_count as usize));
        p.extend_from_slice(&[0, 0]); // callees=0, sites=0
        // proto 1 (child)
        push_var_u32(&mut p, 4);
        p.extend_from_slice(&[0, 0, 0, child_flags, 0, 0]); // nparams=0, len=0, nlocals=0, flags, class=0, text=None
        push_var_u32(&mut p, child_cap_count);
        p.extend_from_slice(child_caps);
        p.extend_from_slice(&[2, 7, 140, 0, 0, 0, 0]); // code_len=2, Undef, Return, pos=[0,0], callees=0, sites=0
        psbc_with_checksum(header_prefix, &p)
    };

    let closure_ops = [135u8, 1u8, 140u8]; // Closure(1), Return
    // Child captures Capture::Cell(0) but parent has no NewCell(0) -> rejected.
    let err = CompiledModule::from_bytes(&build_two_protos(&closure_ops, 2, 0, &[0, 0], 1))
        .expect_err("Capture::Cell without parent NewCell");
    assert!(err.message().contains("NewCell"), "got: {}", err.message());

    // Child with is_program = true or is_module_entry = true -> rejected.
    assert!(
        CompiledModule::from_bytes(&build_two_protos(&closure_ops, 2, 1 << 3, &[], 0)).is_err()
    );
    assert!(
        CompiledModule::from_bytes(&build_two_protos(&closure_ops, 2, 1 << 4, &[], 0)).is_err()
    );

    // 6h. New superinstruction validators: ForLoopLt unused bits & NewCell clobber, and LocalStore imm kind cap.
    let mut bad_for_bits = vec![173u8]; // Op::ForLoopLt(ab = 0x0100, target = 0)
    push_var_u32(&mut bad_for_bits, 0x0100);
    push_var_u32(&mut bad_for_bits, 0);
    bad_for_bits.push(140u8);
    let err = CompiledModule::from_bytes(&build_single_proto(
        &[0],
        &[0],
        0,
        0,
        2,
        ENTRY_FLAGS,
        &bad_for_bits,
        2,
    ))
    .expect_err("ForLoopLt unused bits");
    assert!(err.message().contains("ForLoop"), "got: {}", err.message());

    // ForLoopLt clobbering a NewCell slot (slot 0) must fail NewCell provenance.
    let mut clobber_for = vec![18u8, 0u8, 173u8]; // NewCell(0), ForLoopLt(idx=0, lim=1, target=0)
    push_var_u32(&mut clobber_for, 1 << 16);
    push_var_u32(&mut clobber_for, 0);
    clobber_for.extend_from_slice(&[19u8, 0u8, 140u8]); // GetCell(0), Return
    let err = CompiledModule::from_bytes(&build_single_proto(
        &[0],
        &[0],
        0,
        0,
        2,
        ENTRY_FLAGS,
        &clobber_for,
        4,
    ))
    .expect_err("ForLoopLt clobbering NewCell");
    assert!(err.message().contains("NewCell"), "got: {}", err.message());

    // LocalStore with immediate kind (LOCAL_OP_ADD_I = 5) allows arbitrary i32 y, while kind = 10 is rejected.
    let mut ok_ls_imm = vec![162u8, 5u8]; // LocalStore(LOCAL_OP_ADD_I, dst=0 | src=1<<16, y = -7i32 as u32)
    push_var_u32(&mut ok_ls_imm, 1 << 16);
    push_var_u32(&mut ok_ls_imm, (-7i32) as u32);
    ok_ls_imm.push(140u8);
    assert!(
        CompiledModule::from_bytes(&build_single_proto(
            &[0],
            &[0],
            0,
            0,
            2,
            ENTRY_FLAGS,
            &ok_ls_imm,
            2,
        ))
        .is_ok()
    );

    let mut bad_ls_kind = vec![162u8, 10u8, 0u8, 0u8, 140u8];
    let _ = &mut bad_ls_kind;
    assert!(
        CompiledModule::from_bytes(&build_single_proto(
            &[0],
            &[0],
            0,
            0,
            2,
            ENTRY_FLAGS,
            &bad_ls_kind,
            2,
        ))
        .is_err()
    );

    // 7. Deterministic fuzz sweep with re-signed checksum so mutated bytes hit the full decoder & validator.
    for i in 24..valid.len() {
        for &mask in &[0x01u8, 0x80, 0xff] {
            let mut mutated = valid.clone();
            mutated[i] ^= mask;
            let re_signed = psbc_with_checksum(&mutated[..16], &mutated[24..]);
            let _ = CompiledModule::from_bytes(&re_signed);
        }
    }
}

// ---------- Line offsets ----------

#[test]
fn compile_options_line_offset_shifts_errors_stacks_calls_and_locations() {
    let options = CompileOptions::new().line_offset(1);
    assert_eq!(options.get_line_offset(), 1);

    let rt = Runtime::make();
    let compile_error = rt
        .compile_with("\nconst = ;", &options)
        .expect_err("a compile error is reported");
    assert_eq!(compile_error.kind, DiagnosticKind::ParseError);
    assert_eq!(compile_error.location, Some((1, 7)));
    assert!(
        compile_error
            .message_lossy()
            .ends_with("<program>:1:7\n\n> 1 | const = ;\n    |       ^"),
        "message: {}",
        compile_error.message_lossy()
    );
    let later = rt
        .compile_with("\nconst a = 1\nconst = ;", &options)
        .expect_err("a compile error is reported");
    assert!(
        later
            .message_lossy()
            .ends_with("<program>:2:7\n\n  1 | const a = 1\n> 2 | const = ;\n    |       ^"),
        "message: {}",
        later.message_lossy()
    );

    let compiled = rt
        .compile_with(
            "\nfunction f() { return null.x; }\nfunction describe() { return f.toString(); }\nreturn { f, describe };",
            &options,
        )
        .expect("compile");
    assert_eq!(compiled.line_offset(), 1);

    let (mut session, init) = rt.session(&compiled, &ProgramOptions::new());
    init.json().expect("session init");
    assert_eq!(
        session.call("describe", &[]).json().expect("describe"),
        serde_json::json!("function f() { return null.x; }")
    );
    let diagnosis = session
        .call("f", &[])
        .result
        .expect_err("uncaught TypeError");
    assert_eq!(diagnosis.location, Some((1, 23)));
    assert!(
        diagnosis.message_lossy().contains("<program>:1:23"),
        "message: {}",
        diagnosis.message_lossy()
    );

    let seen: Arc<Mutex<Option<(u32, u32)>>> = Arc::new(Mutex::new(None));
    let rt = Runtime::make().globals({
        let seen = seen.clone();
        move |_| {
            let seen = seen.clone();
            vec![(
                "hostCall",
                HostValue::Function(HostFunction::new(move |_args, call| {
                    *seen.lock().unwrap() = call.location();
                    HostValue::Undefined
                })),
            )]
        }
    });
    let compiled = rt.compile_with("\nhostCall();", &options).expect("compile");
    rt.execute_with(&compiled, &ProgramOptions::new())
        .json()
        .expect("run");
    assert_eq!(*seen.lock().unwrap(), Some((1, 1)));
}

#[test]
fn compiled_module_bytes_round_trip_preserves_line_offset() {
    let rt = Runtime::make();
    let module = rt
        .compile_module_with(
            "\nfunction f() { return null.x; }\nf();\nreturn 1;",
            "offset.js",
            &CompileOptions::new().line_offset(1),
        )
        .expect("compile module");
    assert_eq!(module.line_offset(), 1);
    let bytes = module.to_bytes();
    let decoded = CompiledModule::from_bytes(&bytes).expect("decode");
    assert_eq!(decoded.line_offset(), 1);
    assert_eq!(decoded.to_bytes(), bytes);

    let (mut session, init) = rt.session("return 0;", &ProgramOptions::new());
    init.json().expect("session init");
    let diagnosis = session
        .eval_compiled(&decoded)
        .result
        .expect_err("the module throws on its first line");
    assert_eq!(diagnosis.location, Some((1, 23)));

    // A position map (0x08) is kept: `aaaa` on the third line was written `a`, so `null` is at 15 as written.
    let lowered = "\nconst aaaa = 1;\nconst y = aaaa + null.x;";
    let at = lowered.rfind("aaaa").unwrap() as u32;
    let mapped = rt
        .compile_module_with(
            lowered,
            "positions.js",
            &CompileOptions::new()
                .line_offset(1)
                .positions(psychoscript::PositionMap::new(
                    lowered,
                    [(at..at + 4, "a")],
                    std::iter::empty(),
                )),
        )
        .expect("compile module");
    let bytes = mapped.to_bytes();
    let decoded = CompiledModule::from_bytes(&bytes).expect("decode");
    assert_eq!(decoded.to_bytes(), bytes);
    let diagnosis = session
        .eval_compiled(&decoded)
        .result
        .expect_err("the module throws on its second line");
    assert_eq!(diagnosis.location, Some((2, 15)));

    // A flagged byte beyond the four known bits is refused before it can be read as an offset.
    let plain = rt
        .compile_module("return 1;", "flags.js")
        .expect("compile")
        .to_bytes();
    for flags in [0x10u8, 0x20, 0x80] {
        let payload = [0u8, 0u8, flags];
        let signed = psbc_with_checksum(&plain[..16], &payload);
        let error = CompiledModule::from_bytes(&signed).expect_err("unknown flags are refused");
        assert!(
            error.message().contains("unknown module source flags"),
            "message: {}",
            error.message()
        );
    }
    // Setting source_stripped (0x04) alongside non-empty source text is also rejected.
    let bad_stripped = psbc_with_checksum(&plain[..16], &[0u8, 1u8, b'x', 0x04u8]);
    let stripped_err =
        CompiledModule::from_bytes(&bad_stripped).expect_err("stripped flag with code is refused");
    assert!(
        stripped_err.message().contains("source_stripped"),
        "message: {}",
        stripped_err.message()
    );

    // Stripped bytes of a module with a position map omit flag 0x08 and decode cleanly.
    let stripped_mapped = mapped.to_bytes_stripped();
    // Header is 24 bytes, then name ("positions.js": 1 len + 12 bytes), then empty code (1 len = 0), then flags.
    let flags_offset = 24 + 1 + "positions.js".len() + 1;
    let stripped_flags = stripped_mapped[flags_offset];
    assert_eq!(stripped_flags & 0x04, 0x04, "source_stripped must be set");
    assert_eq!(
        stripped_flags & 0x08,
        0,
        "positions flag must be omitted when stripped"
    );
    let decoded_stripped = CompiledModule::from_bytes(&stripped_mapped).expect("decode stripped");
    assert!(decoded_stripped.is_source_stripped());

    // Setting both source_stripped (0x04) and positions (0x08) -> 0x0c is rejected.
    let bad_combo = psbc_with_checksum(&plain[..16], &[0u8, 0u8, 0x0cu8]);
    let combo_err = CompiledModule::from_bytes(&bad_combo)
        .expect_err("source_stripped + positions flags together must be refused");
    assert!(
        combo_err.message().contains("source_stripped"),
        "message: {}",
        combo_err.message()
    );

    // Decreasing end_line across shifts is rejected in .psbc decode.
    let mut bad_line_payload = Vec::new();
    bad_line_payload.push(0); // name len = 0
    bad_line_payload.push(10); // code len = 10
    bad_line_payload.extend_from_slice(b"0123456789");
    bad_line_payload.push(0x08); // positions flag
    push_var_u32(&mut bad_line_payload, 2); // 2 shifts
    // shift 0: start=0, end=2, end_line=2, delta=+1 (zz=2)
    for v in [0, 2, 2, 2] {
        push_var_u32(&mut bad_line_payload, v);
    }
    // shift 1: start=3, end=5, end_line=1 (decreasing!), delta=+1 (zz=2)
    for v in [3, 5, 1, 2] {
        push_var_u32(&mut bad_line_payload, v);
    }
    push_var_u32(&mut bad_line_payload, 0); // 0 anchors
    let bad_line = psbc_with_checksum(&plain[..16], &bad_line_payload);
    let err = CompiledModule::from_bytes(&bad_line)
        .expect_err("decreasing shift end_line must be refused");
    assert!(
        err.message().contains("invalid position map"),
        "{}",
        err.message()
    );

    // Out-of-range shift end (> code.len()) is rejected in .psbc decode.
    let mut bad_oob_shift = Vec::new();
    bad_oob_shift.push(0); // name len = 0
    bad_oob_shift.push(4); // code len = 4
    bad_oob_shift.extend_from_slice(b"1234");
    bad_oob_shift.push(0x08); // positions flag
    push_var_u32(&mut bad_oob_shift, 1); // 1 shift
    for v in [0, 99, 1, 2] {
        push_var_u32(&mut bad_oob_shift, v);
    }
    push_var_u32(&mut bad_oob_shift, 0);
    let err = CompiledModule::from_bytes(&psbc_with_checksum(&plain[..16], &bad_oob_shift))
        .expect_err("out-of-range shift offset must be refused");
    assert!(
        err.message().contains("invalid position map"),
        "{}",
        err.message()
    );

    // Out-of-range anchor target `to` (> code.len()) is rejected in .psbc decode.
    let mut bad_oob_anchor = Vec::new();
    bad_oob_anchor.push(0); // name len = 0
    bad_oob_anchor.push(4); // code len = 4
    bad_oob_anchor.extend_from_slice(b"1234");
    bad_oob_anchor.push(0x08); // positions flag
    push_var_u32(&mut bad_oob_anchor, 0); // 0 shifts
    push_var_u32(&mut bad_oob_anchor, 1); // 1 anchor
    for v in [0, 2, 99] {
        push_var_u32(&mut bad_oob_anchor, v);
    }
    let err = CompiledModule::from_bytes(&psbc_with_checksum(&plain[..16], &bad_oob_anchor))
        .expect_err("out-of-range anchor target must be refused");
    assert!(
        err.message().contains("invalid position map"),
        "{}",
        err.message()
    );
}

#[test]
fn position_mapped_parse_errors_omit_a_rewritten_lowered_excerpt() {
    let rt = Runtime::make();

    // Written: `const y = a(1); let x; let x;` (second `x` at column 28).
    // Lowered: `const y = (0,__ps_0.a)(1); let x; let x;` (second `x` at column 39).
    let lowered = "const y = (0,__ps_0.a)(1); let x; let x;";
    let call = lowered.find("(0,__ps_0.a)").unwrap() as u32;
    let map = psychoscript::PositionMap::new(lowered, [(call..call + 12, "a")], std::iter::empty());
    let error = rt
        .compile_module_with(lowered, "entry.js", &CompileOptions::new().positions(map))
        .expect_err("the duplicate declaration is a parse error");
    assert_eq!(error.kind, DiagnosticKind::ParseError);
    assert_eq!(error.location, Some((1, 28)));
    let message = error.message_lossy();
    assert!(message.contains("at entry.js:1:28"), "message: {message}");
    assert!(!message.contains("__ps_0"), "message: {message}");
    assert!(
        !message.contains("> 1 |"),
        "a rewritten line must not show the lowered excerpt: {message}"
    );

    // With a wrapper line offset, the mapped location still omits the lowered excerpt.
    let lowered = "\nconst y = (0,__ps_0.a)(1); let x; let x;";
    let call = lowered.find("(0,__ps_0.a)").unwrap() as u32;
    let map = psychoscript::PositionMap::new(lowered, [(call..call + 12, "a")], std::iter::empty());
    let error = rt
        .compile_module_with(
            lowered,
            "entry.js",
            &CompileOptions::new().line_offset(1).positions(map),
        )
        .expect_err("the duplicate declaration is a parse error");
    assert_eq!(error.location, Some((1, 28)));
    let message = error.message_lossy();
    assert!(message.contains("at entry.js:1:28"), "message: {message}");
    assert!(!message.contains("__ps_0"), "message: {message}");
    assert!(!message.contains("> 1 |"), "message: {message}");

    // Equal-width and equal-tail multiline replacements shift no columns (`map.is_empty()`), yet the lowered text
    // still differs from what was written and must not leak when `written_source` is omitted.
    let equal_width = "let x; let x; __ps_0();";
    let start = equal_width.find("__ps_0").unwrap() as u32;
    let eq_map = psychoscript::PositionMap::new(
        equal_width,
        [(start..start + 6, "foobar")],
        std::iter::empty(),
    );
    assert!(eq_map.is_empty());
    let error = rt
        .compile_module_with(
            equal_width,
            "entry.js",
            &CompileOptions::new().positions(eq_map),
        )
        .expect_err("the duplicate declaration is a parse error");
    assert_eq!(error.location, Some((1, 12)));
    let message = error.message_lossy();
    assert!(!message.contains("__ps_0"), "message: {message}");
    assert!(!message.contains("> 1 |"), "message: {message}");

    let multiline = "\nlet x; let x;";
    let ml_map = psychoscript::PositionMap::new(
        multiline,
        [(0..1, "import './m.js'\n")],
        std::iter::empty(),
    );
    assert!(ml_map.is_empty());
    let error = rt
        .compile_module_with(
            multiline,
            "entry.js",
            &CompileOptions::new().positions(ml_map),
        )
        .expect_err("the duplicate declaration is a parse error");
    assert_eq!(error.location, Some((2, 12)));
    assert!(!error.message_lossy().contains("> 2 |"));

    // Even when the error is on a different line from a replacement, omitting the lowered excerpt keeps the
    // previous context line from leaking lowered identifiers like `__ps_0`.
    let lowered = "const y = (0,__ps_0.a)(1);\nlet x; let x;";
    let call = lowered.find("(0,__ps_0.a)").unwrap() as u32;
    let map = psychoscript::PositionMap::new(lowered, [(call..call + 12, "a")], std::iter::empty());
    let error = rt
        .compile_module_with(lowered, "entry.js", &CompileOptions::new().positions(map))
        .expect_err("the duplicate declaration is a parse error");
    assert_eq!(error.location, Some((2, 12)));
    let message = error.message_lossy();
    assert!(message.contains("at entry.js:2:12"), "message: {message}");
    assert!(!message.contains("__ps_0"), "message: {message}");
    assert!(!message.contains("> 2 |"), "message: {message}");

    // With written_source and line_offset > 0, the excerpt renders the written line and caret cleanly.
    let written = "const y = a(1); let x; let x;";
    let lowered = "\nconst y = (0,__ps_0.a)(1); let x; let x;";
    let call = lowered.find("(0,__ps_0.a)").unwrap() as u32;
    let map = psychoscript::PositionMap::new(lowered, [(call..call + 12, "a")], std::iter::empty());
    let error = rt
        .compile_module_with(
            lowered,
            "entry.js",
            &CompileOptions::new()
                .line_offset(1)
                .positions(map.clone())
                .written_source(written),
        )
        .expect_err("the duplicate declaration is a parse error");
    assert_eq!(error.location, Some((1, 28)));
    let message = error.message_lossy();
    let caret = format!("  {:width$} | {}^", "", " ".repeat(27), width = 1);
    assert!(
        message.ends_with(&format!("at entry.js:1:28\n\n> 1 | {written}\n{caret}")),
        "message: {message}"
    );

    // A mismatched/short/empty written_source omits the excerpt instead of rendering a misleading caret.
    for bad_source in ["", "short"] {
        let error = rt
            .compile_module_with(
                lowered,
                "entry.js",
                &CompileOptions::new()
                    .line_offset(1)
                    .positions(map.clone())
                    .written_source(bad_source),
            )
            .expect_err("the duplicate declaration is a parse error");
        assert_eq!(error.location, Some((1, 28)));
        let message = error.message_lossy();
        assert!(
            !message.contains("> 1 |"),
            "bad_source={bad_source:?}: {message}"
        );
    }
}

#[test]
fn compiled_module_psbc_with_25k_anchors_decodes_in_n_log_n() {
    let rt = Runtime::make();
    // 50,000 spaces in a comment + `return 1;` so 25,000 disjoint 1-byte anchors + targets all fit.
    let n = 25_000u32;
    let mut lowered = String::with_capacity(n as usize * 2 + 32);
    lowered.push_str("//");
    for _ in 0..(n * 2) {
        lowered.push(' ');
    }
    lowered.push_str("\nreturn 1;");
    let target = (lowered.len() - 9) as u32;
    let anchors = (0..n).map(|i| {
        let s = 2 + i * 2;
        (s..s + 1, target)
    });
    let map = psychoscript::PositionMap::new(&lowered, std::iter::empty(), anchors);
    let compiled = rt
        .compile_module_with(
            &lowered,
            "many_anchors.js",
            &CompileOptions::new().positions(map),
        )
        .expect("compile");
    let bytes = compiled.to_bytes();
    let start = std::time::Instant::now();
    let decoded = CompiledModule::from_bytes(&bytes).expect("decode 25k anchors");
    let elapsed = start.elapsed();
    assert_eq!(decoded.to_bytes(), bytes);
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "decoding 25k-anchor .psbc took {elapsed:?}, expected O(N log N)"
    );
}

#[test]
fn default_snapshots_omit_line_offset_and_keep_module_source_arrays() {
    let rt = Runtime::make();
    let plain = rt
        .compile_module("return { value: 1 };", "plain.js")
        .expect("compile plain.js");
    let typed = rt
        .compile_module_with(
            "return { value: 1 as number };",
            "typed.ts",
            &CompileOptions::new().typescript(true),
        )
        .expect("compile typed.ts");
    let (mut session, init) = rt.session("return {};", &ProgramOptions::new());
    init.json().expect("session init");
    session.eval_compiled(&plain).json().expect("plain module");
    session.eval_compiled(&typed).json().expect("typed module");
    let saved = session.save().expect("save").0;
    assert!(
        saved["header"]["source"].get("lineOffset").is_none(),
        "an ordinary entry writes no line offset"
    );
    let sources = saved["state"]["modules"]["sources"]
        .as_array()
        .expect("module sources");
    let plain = sources[0].as_array().expect("a module source list");
    assert_eq!(plain.len(), 2);
    assert_eq!(plain[0], serde_json::json!("plain.js"));
    let typed = sources[1].as_array().expect("a module source list");
    assert_eq!(typed.len(), 3);
    assert_eq!(typed[2], serde_json::json!(true));
}

#[test]
fn session_save_restore_preserves_line_offset_for_modules_and_entries() {
    let module = Runtime::make()
        .compile_module_with(
            "\nfunction broken() { return null.x; }\nreturn { broken };",
            "offset.js",
            &CompileOptions::new().line_offset(1),
        )
        .expect("compile module");
    let entry = Runtime::make()
        .compile_with(
            "\nfunction entryBroken() { return null.x; }\nconst m = loadOffset();\nreturn { broken: m.broken, entryBroken };",
            &CompileOptions::new().line_offset(1),
        )
        .expect("compile entry");

    let make_rt = || {
        let module = module.clone();
        Runtime::make().globals(move |_| {
            let module = module.clone();
            vec![(
                "loadOffset",
                HostValue::Function(HostFunction::direct(move |ctx, _| {
                    ctx.eval_compiled(&module)
                })),
            )]
        })
    };

    let rt = make_rt();
    let (session, init) = rt.session(&entry, &ProgramOptions::new());
    init.json().expect("session init");
    let saved = session.save().expect("save");
    assert_eq!(
        saved.0["header"]["source"]["lineOffset"],
        serde_json::json!(1)
    );
    let sources = saved.0["state"]["modules"]["sources"]
        .as_array()
        .expect("module sources");
    let module_source = sources[0].as_array().expect("a module source list");
    assert_eq!(module_source.len(), 4);
    assert_eq!(module_source[3], serde_json::json!(1));

    let bytes = to_bytes(&saved);
    let restored = from_bytes(&bytes).expect("from_bytes");
    let mut restored = make_rt()
        .restore_session(&restored)
        .expect("restore session");
    let module_diagnosis = restored
        .call("broken", &[])
        .result
        .expect_err("the module throws on line 1");
    assert_eq!(module_diagnosis.location, Some((1, 28)));
    let entry_diagnosis = restored
        .call("entryBroken", &[])
        .result
        .expect_err("the entry throws on line 1");
    assert_eq!(entry_diagnosis.location, Some((1, 33)));
}

#[test]
fn suspended_program_resume_preserves_line_offset() {
    let module = Runtime::make()
        .compile_module_with(
            "\nfunction boom() { return null.x; }\nreturn { boom };",
            "offset.js",
            &CompileOptions::new().line_offset(1),
        )
        .expect("compile module");
    let entry = Runtime::make()
        .compile_with(
            "\nconst w = loadOffset(); await wait(); return w.boom();",
            &CompileOptions::new().line_offset(1),
        )
        .expect("compile entry");

    let (started, ready) = std::sync::mpsc::channel();
    let rt1 = Runtime::make().globals({
        let module = module.clone();
        move |_| {
            let module = module.clone();
            let started = started.clone();
            vec![
                (
                    "loadOffset",
                    HostValue::Function(HostFunction::direct(move |ctx, _| {
                        ctx.eval_compiled(&module)
                    })),
                ),
                (
                    "wait",
                    HostValue::Function(
                        HostFunction::new_async(move |_, _| {
                            let _ = started.send(());
                            std::future::pending()
                        })
                        .idempotent(),
                    ),
                ),
            ]
        }
    });

    let program = rt1.program(&entry, &ProgramOptions::new());
    let suspender = program.suspender();
    let suspended = std::thread::scope(|scope| {
        let handle = scope.spawn(move || {
            ready.recv().expect("wait started");
            suspender.suspend(None).expect("suspend")
        });
        let _ = program.run_resumable().expect("first run");
        match handle.join().unwrap() {
            RunOutcome::Suspended(suspended) => suspended,
            RunOutcome::Done(outcome) => panic!(
                "the run did not suspend: {:?}",
                outcome.result.map(|value| value.to_json())
            ),
        }
    });

    let rt2 = Runtime::make().globals(move |_| {
        let module = module.clone();
        vec![
            (
                "loadOffset",
                HostValue::Function(HostFunction::direct(move |ctx, _| {
                    ctx.eval_compiled(&module)
                })),
            ),
            (
                "wait",
                HostValue::Function(
                    HostFunction::new_async(|_, _| async { Ok(HostValue::Undefined) }).idempotent(),
                ),
            ),
        ]
    });

    let bytes = to_bytes(&suspended.state);
    let resumed = rt2
        .resume_bytes(&bytes)
        .expect("resume")
        .run_resumable()
        .expect("resumed run");
    let outcome = match resumed {
        RunOutcome::Done(outcome) => outcome,
        RunOutcome::Suspended(_) => panic!("the resumed run suspended again"),
    };
    let diagnosis = outcome.result.expect_err("the resumed run throws");
    assert_eq!(diagnosis.location, Some((1, 26)));
    let message = diagnosis.message_lossy();
    assert!(
        message.contains("at boom (offset.js:1:26)"),
        "module frame: {message}"
    );
    assert!(message.contains("<program>:1:46"), "entry frame: {message}");
}

const PSBC_MAX_LOCALS: usize = 65_535;
const PSBC_MAX_NEW_OBJECT_PROPS: usize = 65_536;

fn locals_module_source(count: usize) -> String {
    let mut src = String::with_capacity(count * 7 + 32);
    src.push_str("let ");
    for i in 0..count {
        if i > 0 {
            src.push(',');
        }
        src.push('v');
        src.push_str(&i.to_string());
    }
    src.push_str("; return 0;");
    src
}

fn params_module_source(count: usize) -> String {
    let mut src = String::with_capacity(count * 7 + 64);
    src.push_str("function f(");
    for i in 0..count {
        if i > 0 {
            src.push(',');
        }
        src.push('p');
        src.push_str(&i.to_string());
    }
    src.push_str(") { return p0; }\nreturn f(42);");
    src
}

fn eval_module(rt: &Runtime, module: &CompiledModule) -> serde_json::Value {
    let (mut session, init) = rt.session("return {};", &ProgramOptions::new());
    init.json().expect("session init");
    session.eval_compiled(module).json().expect("eval module")
}

#[test]
fn object_literal_past_new_object_cap_round_trips() {
    let mut src = String::with_capacity(PSBC_MAX_NEW_OBJECT_PROPS * 2 + 32);
    src.push_str("let a = 0; return {");
    for i in 0..=PSBC_MAX_NEW_OBJECT_PROPS {
        if i > 0 {
            src.push(',');
        }
        src.push('a');
    }
    src.push_str("};");

    let rt = Runtime::make();
    let module = rt
        .compile_module(&src, "many_props.js")
        .expect("65537-property object literal compiles");
    let expected = serde_json::json!({ "a": 0 });
    let run = |module: &CompiledModule| {
        let (mut session, init) = rt.session("return {};", &ProgramOptions::new());
        init.json().expect("session init");
        session.eval_compiled(module).json().expect("eval module")
    };
    assert_eq!(run(&module), expected);

    let bytes = module.to_bytes();
    let decoded = CompiledModule::from_bytes(&bytes).expect("full .psbc decodes");
    assert_eq!(decoded.to_bytes(), bytes);
    assert_eq!(run(&decoded), expected);

    let stripped = module.to_bytes_stripped();
    let decoded_stripped = CompiledModule::from_bytes(&stripped).expect("stripped .psbc decodes");
    assert_eq!(decoded_stripped.to_bytes(), stripped);
    assert_eq!(run(&decoded_stripped), expected);
}

#[test]
fn locals_at_psbc_cap_round_trip() {
    let rt = Runtime::make().limits(Limits {
        max_source_bytes: Some(1024 * 1024),
        ..Limits::default()
    });
    let src = locals_module_source(PSBC_MAX_LOCALS);
    let module = rt
        .compile_module(&src, "max_locals.js")
        .expect("65535 locals compile");

    let bytes = module.to_bytes();
    let decoded = CompiledModule::from_bytes(&bytes).expect("full .psbc decodes");
    assert_eq!(decoded.to_bytes(), bytes);

    let stripped = module.to_bytes_stripped();
    let decoded_stripped = CompiledModule::from_bytes(&stripped).expect("stripped .psbc decodes");
    assert_eq!(decoded_stripped.to_bytes(), stripped);

    assert_eq!(eval_module(&rt, &decoded), serde_json::json!(0));
    assert_eq!(eval_module(&rt, &decoded_stripped), serde_json::json!(0));
}

#[test]
fn locals_past_psbc_cap_are_rejected_at_compile_time() {
    let rt = Runtime::make().limits(Limits {
        max_source_bytes: Some(1024 * 1024),
        ..Limits::default()
    });
    let src = locals_module_source(PSBC_MAX_LOCALS + 1);
    let err = rt
        .compile_module(&src, "too_many_locals.js")
        .expect_err("65536 locals must fail compilation");
    assert_eq!(err.kind, DiagnosticKind::ParseError);
    assert!(
        err.message_lossy().contains(&PSBC_MAX_LOCALS.to_string()),
        "message should name the local cap: {}",
        err.message_lossy()
    );
}

#[test]
fn params_at_psbc_cap_round_trip() {
    let rt = Runtime::make().limits(Limits {
        max_source_bytes: Some(1024 * 1024),
        ..Limits::default()
    });
    let src = params_module_source(PSBC_MAX_LOCALS);
    let module = rt
        .compile_module(&src, "max_params.js")
        .expect("65535 params compile");

    let bytes = module.to_bytes();
    let decoded = CompiledModule::from_bytes(&bytes).expect("full .psbc decodes");
    assert_eq!(decoded.to_bytes(), bytes);
    assert_eq!(eval_module(&rt, &decoded), serde_json::json!(42));

    let stripped = module.to_bytes_stripped();
    let decoded_stripped = CompiledModule::from_bytes(&stripped).expect("stripped .psbc decodes");
    assert_eq!(decoded_stripped.to_bytes(), stripped);
    assert_eq!(eval_module(&rt, &decoded_stripped), serde_json::json!(42));
}

#[test]
fn params_past_psbc_cap_are_rejected_at_compile_time() {
    let rt = Runtime::make().limits(Limits {
        max_source_bytes: Some(1024 * 1024),
        ..Limits::default()
    });
    let src = params_module_source(PSBC_MAX_LOCALS + 1);
    let err = rt
        .compile_module(&src, "too_many_params.js")
        .expect_err("65536 params must fail compilation");
    assert_eq!(err.kind, DiagnosticKind::ParseError);
    assert!(
        err.message_lossy().contains(&PSBC_MAX_LOCALS.to_string()),
        "message should name the parameter cap: {}",
        err.message_lossy()
    );
}

#[test]
fn function_local_overflow_reports_function_line() {
    let rt = Runtime::make().limits(Limits {
        max_source_bytes: Some(1024 * 1024),
        ..Limits::default()
    });
    let mut src = String::from("let ok = 1;\nfunction g() { let ");
    for i in 0..=PSBC_MAX_LOCALS {
        if i > 0 {
            src.push(',');
        }
        src.push('v');
        src.push_str(&i.to_string());
    }
    src.push_str("; }\nreturn ok;");
    let err = rt
        .compile_module(&src, "function_locals.js")
        .expect_err("65536 function locals must fail compilation");
    assert_eq!(err.kind, DiagnosticKind::ParseError);
    assert_eq!(
        err.location.map(|(line, _)| line),
        Some(2),
        "overflow should report the function's line: {}",
        err.message_lossy()
    );
}

#[test]
fn plain_program_past_psbc_local_cap_still_compiles_and_runs() {
    let mut src = String::from("let a;\nlet b = [7];\n");
    for _ in 0..21_846 {
        src.push_str("[a] = b;\n");
    }
    src.push_str("return a;");
    assert!(
        src.len() < 256 * 1024,
        "source {} bytes should fit the default limit",
        src.len()
    );
    assert_eq!(
        Runtime::make()
            .execute(&src)
            .json()
            .expect("plain program runs"),
        serde_json::json!(7)
    );
}
