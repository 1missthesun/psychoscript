//! `Limits::max_source_bytes`: defaults to `DEFAULT_MAX_SOURCE_BYTES` (256 KiB) and survives suspend/resume.

#![cfg(feature = "compiler")]

use std::sync::mpsc;

use psychoscript::{
    DEFAULT_MAX_SOURCE_BYTES, DiagnosticKind, HostFunction, HostValue, Limits, ProgramOptions,
    RunOutcome, Runtime, from_bytes, to_bytes,
};
use serde_json::json;

fn padded(bytes: usize, tail: &str) -> String {
    format!(
        "// {}\n{tail}",
        "a".repeat(bytes.saturating_sub(tail.len() + 4))
    )
}

#[test]
fn source_size_bound_defaults_to_256kib_and_is_configurable() {
    let over_default = padded(DEFAULT_MAX_SOURCE_BYTES + 1, "return 42");
    let err = Runtime::make().compile(&over_default).unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::ParseError);
    assert!(
        err.message_lossy()
            .contains(&DEFAULT_MAX_SOURCE_BYTES.to_string())
    );

    let one_mib = 1 << 20;
    let rt = Runtime::make().limits(Limits {
        max_source_bytes: Some(one_mib),
        ..Limits::default()
    });
    let at_1m = padded(one_mib, "return 99");
    assert_eq!(at_1m.len(), one_mib);
    let compiled = rt.compile(&at_1m).expect("1 MiB fits under 1 MiB limit");
    assert_eq!(rt.execute(&compiled).json().unwrap(), json!(99));
    assert_eq!(rt.execute(at_1m.as_str()).json().unwrap(), json!(99));
    assert_eq!(
        rt.compile(&padded(one_mib + 1, "return 99"))
            .unwrap_err()
            .kind,
        DiagnosticKind::ParseError
    );
}

#[test]
fn large_program_survives_suspend_and_resume() {
    let (started, ready) = mpsc::channel();
    let rt1 = Runtime::make()
        .limits(Limits {
            max_source_bytes: Some(1 << 20),
            ..Limits::default()
        })
        .globals(move |_| {
            let started = started.clone();
            [(
                "wait",
                HostFunction::new_async(move |_, _| {
                    let _ = started.send(());
                    std::future::pending()
                })
                .idempotent(),
            )]
        });
    let code = padded(300 * 1024, "await wait(); return 7");
    let program = rt1.program(code.as_str(), &ProgramOptions::new());
    let suspender = program.suspender();
    let state = std::thread::scope(|s| {
        let h = s.spawn(move || {
            ready.recv().unwrap();
            suspender.suspend(None).unwrap()
        });
        let _ = program.run_resumable().unwrap();
        let RunOutcome::Suspended(suspended) = h.join().unwrap() else {
            panic!("expected suspended")
        };
        suspended.state
    });
    let state = from_bytes(&to_bytes(&state)).unwrap();

    // Resumes on a default-limit runtime: the limit bounds the source a run starts from, not a saved state's.
    let rt2 = Runtime::make().globals(|_| {
        [(
            "wait",
            HostFunction::new_async(|_, _| async { Ok(HostValue::Undefined) }).idempotent(),
        )]
    });
    let RunOutcome::Done(outcome) = rt2.resume(&state).unwrap().run_resumable().unwrap() else {
        panic!("expected done")
    };
    assert_eq!(outcome.json().unwrap(), json!(7));
}
