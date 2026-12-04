use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use psychoscript::{
    Clock, CompiledModule, Data, DiagnosticKind, HostError, HostFunction, HostValue, Limits,
    ProgramOptions, RunOutcome, Runtime, from_bytes, to_bytes,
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
