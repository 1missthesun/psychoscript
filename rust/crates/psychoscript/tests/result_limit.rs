//! `Limits::max_result_bytes`: the run's result held to a limit of its own, whole or not at all, apart from the logs'
//! `max_output_bytes`. Unset, the result shares `max_output_bytes` with the logs and is cut into a string, as the
//! reference does.

#![cfg(feature = "compiler")]

use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use psychoscript::{
    Diagnostic, DiagnosticKind, HostFunction, HostValue, LimitNames, Limits, LiveSession, Outcome,
    ProgramOptions, RunOutcome, Runtime, Snapshot, from_bytes, to_bytes,
};
use serde_json::json;

fn failed(o: &Outcome) -> &Diagnostic {
    match &o.result {
        Ok(v) => panic!("expected a failure, got {v:?}"),
        Err(e) => e,
    }
}

/// A result of 2000 numbers (well over 100 bytes of JSON) after two log lines.
const BIG: &str = "console.log('one'); console.log('two'); return { values: Array.from({ length: 2000 }, (_, i) => i) };";

#[test]
fn unset_the_result_shares_the_output_limit_and_is_cut_as_before() {
    let out = Runtime::make()
        .limits(Limits {
            max_output_bytes: Some(100),
            ..Limits::default()
        })
        .execute(BIG);
    assert!(out.truncated);
    let text = out.json().unwrap();
    assert!(
        text.as_str()
            .is_some_and(|s| s.contains("[result truncated:")),
        "{text}"
    );
}

#[test]
fn a_result_within_its_own_limit_comes_back_whole() {
    let out = Runtime::make()
        .limits(Limits {
            max_output_bytes: Some(100),
            max_result_bytes: Some(1 << 20),
            ..Limits::default()
        })
        .execute(BIG);
    let value = out.json().unwrap();
    assert_eq!(
        value["values"].as_array().map(Vec::len),
        Some(2000),
        "{value}"
    );
    assert_eq!(value["values"][1999], json!(1999));
    // The logs have all of max_output_bytes to themselves: the result no longer takes its share.
    assert_eq!(
        out.logs
            .iter()
            .map(|l| l.to_string_lossy())
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
    assert!(!out.truncated);
}

#[test]
fn logs_exceeding_output_limit_still_keep_result_whole_under_max_result_bytes() {
    let code = r#"
        const items = Array.from({ length: 50 }, (_, i) => i);
        for (let i = 0; i < 10; i++) console.log('log-line-' + i + '-xxxxxxxxxx');
        return { ok: true, items };
    "#;
    let out = Runtime::make()
        .limits(Limits {
            max_output_bytes: Some(80),
            max_result_bytes: Some(4096),
            ..Limits::default()
        })
        .execute(code);
    let value = out.json().expect("result must stay whole");
    assert_eq!(value["ok"], json!(true));
    assert_eq!(value["items"].as_array().map(Vec::len), Some(50));
    assert!(out.truncated, "logs were truncated");
    assert!(
        out.log_lines()
            .last()
            .is_some_and(|line| line.starts_with("[logs truncated:")),
        "{:?}",
        out.log_lines()
    );
}

#[test]
fn a_result_over_its_own_limit_fails_the_run_and_is_never_a_string() {
    let out = Runtime::make()
        .limits(Limits {
            max_result_bytes: Some(1000),
            ..Limits::default()
        })
        .execute(BIG);
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::ResultLimitExceeded);
    let message = e.message_lossy();
    assert!(
        message.starts_with("The result is ")
            && message.ends_with(
                " bytes of JSON, over its limit of 1000 bytes; raise Limits::max_result_bytes."
            ),
        "{message}"
    );
    // At the limit exactly, it passes.
    let exact = Runtime::make()
        .limits(Limits {
            max_result_bytes: Some(7),
            ..Limits::default()
        })
        .execute("return 'abcde'");
    assert_eq!(exact.json().unwrap(), json!("abcde"));
}

#[test]
fn result_limit_exceeded_preserves_logs_and_has_empty_warnings_even_with_unhandled_rejection() {
    let code = r#"
        console.log('alpha');
        console.log('beta');
        Promise.reject(new Error('unhandled boom ' + 'x'.repeat(200)));
        return { payload: 'a'.repeat(500) };
    "#;
    let out = Runtime::make()
        .limits(Limits {
            max_output_bytes: Some(100),
            max_result_bytes: Some(64),
            ..Limits::default()
        })
        .execute(code);
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::ResultLimitExceeded);
    assert!(
        out.warnings.is_empty(),
        "failed outcome must not leak unhandled rejections as warnings: {:?}",
        out.warnings
    );
    assert_eq!(out.log_lines(), ["alpha", "beta"]);
    assert!(
        !out.truncated,
        "logs fit in max_output_bytes and warnings are empty so truncated must be false"
    );

    // When logs themselves exceed max_output_bytes on a ResultLimitExceeded outcome, logs are still bounded.
    let noisy = r#"
        for (let i = 0; i < 30; i++) console.log('line-' + i + '-yyyyyyyyyy');
        Promise.reject(new Error('unhandled'));
        return 'z'.repeat(500);
    "#;
    let out = Runtime::make()
        .limits(Limits {
            max_output_bytes: Some(60),
            max_result_bytes: Some(64),
            ..Limits::default()
        })
        .execute(noisy);
    assert_eq!(failed(&out).kind, DiagnosticKind::ResultLimitExceeded);
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert!(out.truncated);
    assert!(
        out.log_lines()
            .last()
            .is_some_and(|line| line.starts_with("[logs truncated:")),
        "{:?}",
        out.log_lines()
    );
}

#[test]
fn multibyte_utf8_json_escapes_and_undefined_or_null_are_measured_in_json_bytes() {
    // Each tuple: (JS expression, exact JSON byte length, expected serde_json::Value)
    let cases = [
        // `"🦀"` = 1 + 4 + 1 = 6 UTF-8 bytes
        ("return '🦀'", 6usize, json!("🦀")),
        // `"\n"` = 1 + 2 + 1 = 4 bytes
        ("return '\\n'", 4usize, json!("\n")),
        // `"\u0000"` = 1 + 6 + 1 = 8 bytes
        ("return '\\u0000'", 8usize, json!("\u{0000}")),
        // `undefined` crosses as `null` = 4 bytes
        ("return undefined", 4usize, json!(null)),
        // `null` = 4 bytes
        ("return null", 4usize, json!(null)),
    ];
    for (code, exact_bytes, expected) in cases {
        let ok = Runtime::make()
            .limits(Limits {
                max_result_bytes: Some(exact_bytes),
                ..Limits::default()
            })
            .execute(code);
        assert_eq!(
            ok.json().unwrap(),
            expected,
            "{code} should pass at exact limit {exact_bytes}"
        );

        let over = Runtime::make()
            .limits(Limits {
                max_result_bytes: Some(exact_bytes - 1),
                ..Limits::default()
            })
            .execute(code);
        let e = failed(&over);
        assert_eq!(
            e.kind,
            DiagnosticKind::ResultLimitExceeded,
            "{code} should fail at limit {}",
            exact_bytes - 1
        );
        let msg = e.message_lossy();
        assert!(
            msg.contains(&format!(
                "The result is {exact_bytes} bytes of JSON, over its limit of {} bytes;",
                exact_bytes - 1
            )),
            "{code}: {msg}"
        );
    }
}

#[test]
fn limit_names_max_result_bytes_custom_blank_and_restore() {
    // Custom setting name appears in ResultLimitExceeded.
    let out = Runtime::make()
        .limits(Limits {
            max_result_bytes: Some(8),
            names: LimitNames {
                max_result_bytes: Some("max_result_mb"),
                ..LimitNames::default()
            },
            ..Limits::default()
        })
        .execute("return '0123456789'");
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::ResultLimitExceeded);
    assert!(
        e.message_lossy().ends_with("; raise max_result_mb."),
        "{}",
        e.message_lossy()
    );

    // Blank / whitespace-only names fall back to the default Limits::max_result_bytes.
    for blank in [Some(""), Some("   "), Some("\t\n")] {
        let out = Runtime::make()
            .limits(Limits {
                max_result_bytes: Some(8),
                names: LimitNames {
                    max_result_bytes: blank,
                    ..LimitNames::default()
                },
                ..Limits::default()
            })
            .execute("return '0123456789'");
        let msg = failed(&out).message_lossy();
        assert!(
            msg.ends_with("; raise Limits::max_result_bytes."),
            "blank {blank:?}: {msg}"
        );
        assert!(!msg.contains("; raise ."), "{msg}");
    }

    // Setting names are never saved in snapshots: restore_session uses the resuming runtime's name.
    let saving = Runtime::make().limits(Limits {
        max_result_bytes: Some(8),
        names: LimitNames {
            max_result_bytes: Some("saved_result_setting"),
            ..LimitNames::default()
        },
        ..Limits::default()
    });
    let (session, start) = saving.session(
        "return { big() { return '0123456789'; } };",
        &ProgramOptions::default(),
    );
    start.result.expect("session start");
    let bytes = to_bytes(&session.save().expect("save"));
    assert!(
        !String::from_utf8_lossy(&bytes).contains("saved_result_setting"),
        "snapshot must not hold setting names"
    );

    let resuming = Runtime::make().limits(Limits {
        names: LimitNames {
            max_result_bytes: Some("resumed_result_setting"),
            ..LimitNames::default()
        },
        ..Limits::default()
    });
    let mut restored = resuming
        .restore_session(&from_bytes(&bytes).expect("decodes"))
        .expect("restores");
    let out = restored.call("big", &[]);
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::ResultLimitExceeded);
    assert!(
        e.message_lossy()
            .ends_with("; raise resumed_result_setting."),
        "{}",
        e.message_lossy()
    );
}

#[test]
fn a_zero_result_limit_is_refused() {
    let refused = std::panic::catch_unwind(|| {
        drop(Runtime::make().limits(Limits {
            max_result_bytes: Some(0),
            ..Limits::default()
        }))
    });
    let message = refused.expect_err("max_result_bytes 0 is refused");
    let text = message
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| message.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default();
    assert!(
        text.contains("max_result_bytes must be at least 1"),
        "{text}"
    );
}

#[test]
fn session_call_and_eval_module_and_tiny_limit_startup() {
    let rt = Runtime::make().limits(Limits {
        max_result_bytes: Some(2),
        names: LimitNames {
            max_result_bytes: Some("host_result_limit"),
            ..LimitNames::default()
        },
        ..Limits::default()
    });

    // Session::start succeeds even with max_result_bytes = 2 (smaller than `"null"` = 4 bytes).
    let (mut session, start) = rt.session(
        "let n = 0; return { inc() { n += 1; return n; }, big() { return 'abcdef'; } };",
        &ProgramOptions::default(),
    );
    assert_eq!(start.json().expect("session start succeeds"), json!(null));

    // A call returning a result within 2 bytes succeeds (`"1"` = 1 byte).
    assert_eq!(session.call("inc", &[]).json().unwrap(), json!(1));

    // A call exceeding 2 bytes fails with ResultLimitExceeded, and leaves the session usable!
    let over = session.call("big", &[]);
    let e = failed(&over);
    assert_eq!(e.kind, DiagnosticKind::ResultLimitExceeded);
    assert!(
        e.message_lossy().ends_with("; raise host_result_limit."),
        "{}",
        e.message_lossy()
    );

    // Subsequent calls and save() still work after ResultLimitExceeded.
    assert_eq!(session.call("inc", &[]).json().unwrap(), json!(2));
    assert!(session.save().is_ok(), "session remains saveable");

    // Session::eval_module also enforces max_result_bytes: 2.
    assert_eq!(
        session.eval_module("return 7;", "ok.js").json().unwrap(),
        json!(7)
    );
    let mod_over = session.eval_module("return 'too-big';", "big.js");
    let e = failed(&mod_over);
    assert_eq!(e.kind, DiagnosticKind::ResultLimitExceeded);
    assert!(
        e.message_lossy().ends_with("; raise host_result_limit."),
        "{}",
        e.message_lossy()
    );
    // Still usable after eval_module hits ResultLimitExceeded.
    assert_eq!(session.call("inc", &[]).json().unwrap(), json!(3));

    // LiveSession::start and LiveSession::start_boot_only also succeed with max_result_bytes = 2.
    let mut live = rt
        .live_session("return { ok: true };", &ProgramOptions::default())
        .expect("live_session start succeeds with max_result_bytes: Some(2)");
    assert_eq!(
        live.eval_module("return 9;", "small.js").json().unwrap(),
        json!(9)
    );
    let live_over = live.eval_module("return 'abcdef';", "large.js");
    let e = failed(&live_over);
    assert_eq!(e.kind, DiagnosticKind::ResultLimitExceeded);
    assert!(
        e.message_lossy().ends_with("; raise host_result_limit."),
        "{}",
        e.message_lossy()
    );
    assert!(
        !live.is_fatal(),
        "ResultLimitExceeded does not poison LiveSession"
    );

    // LiveSession::enter_with inherits previous.names.max_result_bytes and restores limits afterwards.
    live.enter_with(
        &Limits {
            max_result_bytes: Some(10),
            ..Limits::default()
        },
        |_ctx| {},
    )
    .expect("enter_with succeeds");
    let after_enter_with = live.eval_module("return 'abcdef';", "after.js");
    let e = failed(&after_enter_with);
    assert_eq!(e.kind, DiagnosticKind::ResultLimitExceeded);
    assert!(
        e.message_lossy().ends_with("; raise host_result_limit."),
        "{}",
        e.message_lossy()
    );

    let mut boot_only =
        LiveSession::start_boot_only(&rt, &ProgramOptions::default()).expect("start_boot_only");
    assert_eq!(
        boot_only.eval_module("return 5;", "b.js").json().unwrap(),
        json!(5)
    );
    assert_eq!(
        failed(&boot_only.eval_module("return 'abcdef';", "b2.js")).kind,
        DiagnosticKind::ResultLimitExceeded
    );
}

fn step_runtime(started: Option<mpsc::Sender<()>>, limits: Limits) -> Runtime {
    let started = Arc::new(Mutex::new(started));
    Runtime::make().limits(limits).globals(move |_| {
        let started = started.clone();
        [(
            "step",
            HostValue::Function(
                HostFunction::new_async(move |args, _| {
                    let n = args.first().and_then(HostValue::as_f64).unwrap_or(0.0);
                    let started = started.clone();
                    async move {
                        if n == 2.0 {
                            let send = started.lock().unwrap().take();
                            if let Some(send) = send {
                                let _ = send.send(());
                                std::future::pending::<()>().await;
                            }
                        }
                        Ok(HostValue::from(n * 10.0))
                    }
                })
                .idempotent(),
            ),
        )]
    })
}

fn suspend_program(rt: Runtime, code: &str, ready: mpsc::Receiver<()>) -> Snapshot {
    let program = rt.program(code, &ProgramOptions::default());
    let suspender = program.suspender();
    let handle = thread::spawn(move || {
        ready.recv().expect("the run reaches step(2)");
        suspender.suspend(None)
    });
    let outcome = program.run_resumable().expect("the run is not interrupted");
    let suspended = handle
        .join()
        .expect("the suspender's thread")
        .expect("the run suspends");
    assert!(
        matches!(outcome, RunOutcome::Suspended(_)),
        "run_resumable must report the suspension too"
    );
    let RunOutcome::Suspended(suspended) = suspended else {
        panic!("the suspender reported a finished run");
    };
    suspended.state
}

#[test]
fn run_resumable_suspend_and_resume_preserves_max_result_bytes_and_uses_resuming_name() {
    let code = r#"
        const a = await step(1);
        const b = await step(2);
        return { sum: a + b, pad: 'x'.repeat(200) };
    "#;
    let (started, ready) = mpsc::channel();
    let state = suspend_program(
        step_runtime(
            Some(started),
            Limits {
                max_result_bytes: Some(32),
                names: LimitNames {
                    max_result_bytes: Some("saved_resumable_name"),
                    ..LimitNames::default()
                },
                ..Limits::default()
            },
        ),
        code,
        ready,
    );
    let bytes = to_bytes(&state);
    assert!(
        !String::from_utf8_lossy(&bytes).contains("saved_resumable_name"),
        "snapshot must not hold setting names"
    );

    let resumed_rt = step_runtime(
        None,
        Limits {
            names: LimitNames {
                max_result_bytes: Some("resumed_resumable_name"),
                ..LimitNames::default()
            },
            ..Limits::default()
        },
    );
    let finished = resumed_rt
        .resume(&from_bytes(&bytes).expect("decodes"))
        .expect("resumes")
        .run()
        .expect("completes");
    let e = failed(&finished);
    assert_eq!(e.kind, DiagnosticKind::ResultLimitExceeded);
    assert!(
        e.message_lossy()
            .ends_with("; raise resumed_resumable_name."),
        "{}",
        e.message_lossy()
    );
}

#[test]
fn the_result_limit_is_saved_with_a_session_and_only_when_set() {
    let rt = Runtime::make().limits(Limits {
        max_result_bytes: Some(1000),
        ..Limits::default()
    });
    let (session, start) = rt.session(
        "return { big() { return Array.from({ length: 2000 }, (_, i) => i); } };",
        &ProgramOptions::default(),
    );
    start.result.expect("session start");
    let bytes = to_bytes(&session.save().expect("save"));
    let mut restored = Runtime::make()
        .restore_session(&from_bytes(&bytes).expect("decodes"))
        .expect("restores");
    assert_eq!(
        failed(&restored.call("big", &[])).kind,
        DiagnosticKind::ResultLimitExceeded
    );

    let (plain, start) = Runtime::make().session("return {};", &ProgramOptions::default());
    start.result.expect("session start");
    let plain = to_bytes(&plain.save().expect("save"));
    assert!(!String::from_utf8_lossy(&plain).contains("maxResultBytes"));

    for bad in [
        json!(0),
        json!(-1),
        json!("foo"),
        json!(1.5),
        json!(true),
        json!(null),
    ] {
        let mut forged: serde_json::Value = serde_json::from_slice(&bytes).expect("snapshot json");
        forged["header"]["limits"]["maxResultBytes"] = bad.clone();
        let snap = from_bytes(&serde_json::to_vec(&forged).unwrap()).expect("decodes");
        let err = Runtime::make()
            .restore_session(&snap)
            .err()
            .unwrap_or_else(|| panic!("forged maxResultBytes={bad} must be refused"));
        assert!(
            err.message.contains("Invalid snapshot:")
                && err.message.contains("the result limit is out of range"),
            "forged {bad}: {}",
            err.message
        );
    }
}
