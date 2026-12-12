//! Behavior when built without the `compiler` feature (`--no-default-features`).

#![cfg(not(feature = "compiler"))]

use std::cell::RefCell;
use std::rc::Rc;

use psychoscript::{
    Compiled, DEFAULT_MAX_SOURCE_BYTES, DiagnosticKind, LiveSession, ProgramOptions, Runtime, Val,
    trim_thread_caches,
};

const DISABLED_MSG: &str =
    "runtime JS compilation is disabled (compiled without `compiler` feature)";

#[test]
fn runtime_source_compilation_returns_clean_error_without_compiler() {
    assert_eq!(DEFAULT_MAX_SOURCE_BYTES, 256 * 1024);
    trim_thread_caches();

    let rt = Runtime::make();

    let err = rt.compile("return 1;").expect_err("compile disabled");
    assert_eq!(err.kind, DiagnosticKind::ParseError);
    assert!(
        err.message_lossy().contains(DISABLED_MSG),
        "unexpected message: {}",
        err.message_lossy()
    );

    let err = rt
        .compile_module("return 1;", "mod.js")
        .expect_err("compile_module disabled");
    assert_eq!(err.kind, DiagnosticKind::ParseError);
    assert!(
        err.message_lossy().contains(DISABLED_MSG),
        "unexpected message: {}",
        err.message_lossy()
    );

    let err = rt
        .execute("return 1;")
        .result
        .expect_err("execute source disabled");
    assert_eq!(err.kind, DiagnosticKind::ParseError);
    assert!(
        err.message_lossy().contains(DISABLED_MSG),
        "unexpected message: {}",
        err.message_lossy()
    );
}

#[test]
fn start_boot_only_and_builtins_work_without_compiler() {
    let rt = Runtime::make();

    // Prebuilt empty program executes cleanly with no compiler.
    let empty = Compiled::empty();
    assert!(rt.execute(&empty).result.is_ok());

    // LiveSession::start_boot_only runs built-ins including Array.fromAsync and String.normalize.
    let mut session =
        LiveSession::start_boot_only(&rt, &ProgramOptions::new()).expect("start_boot_only");
    let out = Rc::new(RefCell::new(Vec::<f64>::new()));
    let out_clone = out.clone();
    session
        .enter(|ctx| {
            // String.prototype.normalize works without compiler.
            let decomposed = ctx.string("e\u{0301}");
            let norm = ctx.get(decomposed, "normalize").unwrap();
            let composed = ctx.call(norm, decomposed, &[]).unwrap();
            assert_eq!(ctx.text(composed).as_deref(), Some("\u{00e9}"));

            // Array.fromAsync runs prebuilt bytecode without invoking the compiler.
            let array_ctor = ctx.get_global("Array").unwrap();
            let from_async = ctx.get(array_ctor, "fromAsync").unwrap();
            let src = ctx.array(&[Val::num(1.0), Val::num(2.0), Val::num(3.0)]);
            let mapper = ctx
                .local_fn("mapItem", |_ctx, args| {
                    let v = args.get(0).as_f64().unwrap_or(0.0);
                    let i = args.get(1).as_f64().unwrap_or(0.0);
                    Ok(Val::num(v * 10.0 + i))
                })
                .unwrap();
            let promise = ctx.call(from_async, array_ctor, &[src, mapper]).unwrap();
            let then_fn = ctx.get(promise, "then").unwrap();
            let on_ok = ctx
                .local_fn("onOk", move |ctx, args| {
                    let arr = args.get(0);
                    let len = ctx.array_len(arr).unwrap_or(0);
                    let mut vals = Vec::with_capacity(len);
                    for i in 0..len {
                        vals.push(ctx.get_index(arr, i as u32).unwrap().as_f64().unwrap());
                    }
                    *out_clone.borrow_mut() = vals;
                    Ok(Val::undefined())
                })
                .unwrap();
            ctx.call(then_fn, promise, &[on_ok]).unwrap();
        })
        .expect("enter");

    assert_eq!(*out.borrow(), vec![10.0, 21.0, 32.0]);
}
