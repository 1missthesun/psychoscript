//! Integration tests for the host's clock and randomness: `Runtime::clock` with `FixedClock`, `SystemClock` and a
//! host's own stepping or DST-like `ClockProvider`, and `Runtime::random` with `SeededRandom`, `DisabledRandom` and a
//! host's own `RandomProvider`; both are host configuration, so a resumed run, a restored `Session` and a
//! `LiveSession` use the runtime they run under. It also checks how `std:*` modules resolve, or say why they can't.

#![cfg(feature = "compiler")]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use psychoscript::{
    ClockProvider, DisabledClock, DisabledRandom, FixedClock, HostFunction, HostValue, Json,
    ProgramOptions, RandomProvider, RunOutcome, Runtime, SeededRandom, Snapshot, SystemClock,
    from_bytes, to_bytes,
};
use serde_json::json;

fn run(rt: &Runtime, code: &str) -> Json {
    match rt.execute(code).result {
        Ok(value) => value.to_json(),
        Err(d) => json!({ "uncaught": d.message_lossy() }),
    }
}

/// `[name, message]` of what `expr` throws.
fn thrown(rt: &Runtime, expr: &str) -> Json {
    run(
        rt,
        &format!("try {{ return {expr} }} catch (e) {{ return [e.name, e.message] }}"),
    )
}

/// `[name, message]` of what the statements in `code` throw.
fn thrown_code(rt: &Runtime, code: &str) -> Json {
    run(
        rt,
        &format!("try {{ {code} }} catch (e) {{ return [e.name, e.message] }}"),
    )
}

/// The diagnostic message of a run that failed without a catch.
fn failure(rt: &Runtime, code: &str) -> String {
    rt.execute(code).result.unwrap_err().message_lossy()
}

// ---------- ClockProvider ----------

#[test]
fn a_fixed_utc_clock_reads_zero_and_the_utc_zone() {
    let rt = Runtime::make().clock(FixedClock::utc(0.0));
    assert_eq!(run(&rt, "return Date.now()"), json!(0));
    assert_eq!(run(&rt, "return new Date().getTime()"), json!(0));
    assert_eq!(
        run(&rt, "return new Date().toISOString()"),
        json!("1970-01-01T00:00:00.000Z")
    );
    assert_eq!(run(&rt, "return Date()"), json!("1970-01-01T00:00:00.000Z"));
    assert_eq!(run(&rt, "return new Date().getTimezoneOffset()"), json!(0));
    assert_eq!(
        run(&rt, "return new Date().toDateString()"),
        json!("Thu Jan 01 1970")
    );
    assert_eq!(
        run(&rt, "return new Date().toTimeString()"),
        json!("00:00:00 GMT+0000 (Coordinated Universal Time)")
    );
}

#[test]
fn a_fixed_utc_clock_answers_getters_and_local_constructors_in_utc() {
    // 2026-01-01T12:00:00Z.
    const NOON: f64 = 1_767_268_800_000.0;
    let rt = Runtime::make().clock(FixedClock::utc(NOON));
    assert_eq!(
        run(
            &rt,
            "return [new Date().getFullYear(), new Date().getMonth(), new Date().getDate(), new Date().getHours(), new Date().getMinutes()]"
        ),
        json!([2026, 0, 1, 12, 0])
    );
    assert_eq!(
        run(&rt, "return new Date(2026, 0, 1, 12, 0).toISOString()"),
        json!("2026-01-01T12:00:00.000Z")
    );
    assert_eq!(
        run(&rt, "return Date.parse('2026-01-01T12:00:00')"),
        json!(1_767_268_800_000i64)
    );
    assert_eq!(
        run(&rt, "return new Date('2026-01-01T12:00:00').toISOString()"),
        json!("2026-01-01T12:00:00.000Z")
    );
    assert_eq!(
        run(
            &rt,
            "const d = new Date(2026, 0, 1, 12, 0); d.setHours(6); return d.toISOString()"
        ),
        json!("2026-01-01T06:00:00.000Z")
    );
}

#[test]
fn a_fixed_clock_in_est_shifts_local_time_behind_utc() {
    // 2026-01-01T12:00:00Z, five hours behind UTC.
    const NOON: f64 = 1_767_268_800_000.0;
    let rt = Runtime::make().clock(FixedClock::with_offset(NOON, -18_000_000.0, "EST"));
    assert_eq!(
        run(&rt, "return new Date().getTimezoneOffset()"),
        json!(300)
    );
    assert_eq!(
        run(
            &rt,
            "return [new Date().getHours(), new Date().getMinutes(), new Date().getDate()]"
        ),
        json!([7, 0, 1])
    );
    assert_eq!(
        run(&rt, "return new Date().toDateString()"),
        json!("Thu Jan 01 2026")
    );
    assert_eq!(
        run(&rt, "return new Date().toTimeString()"),
        json!("07:00:00 GMT-0500 (EST)")
    );
    // A local wall time of noon is 17:00Z.
    assert_eq!(
        run(&rt, "return new Date(2026, 0, 1, 12, 0).toISOString()"),
        json!("2026-01-01T17:00:00.000Z")
    );
    assert_eq!(
        run(&rt, "return Date.parse('2026-01-01T12:00:00')"),
        json!(1_767_286_800_000i64)
    );
    assert_eq!(
        run(&rt, "return Date.parse('Jan 1, 2026 12:00:00')"),
        json!(1_767_286_800_000i64)
    );
    assert_eq!(
        run(&rt, "return new Date('2026-01-01T12:00:00').toISOString()"),
        json!("2026-01-01T17:00:00.000Z")
    );
    // A local 09:15 set on a local-noon Date is 14:15Z.
    assert_eq!(
        run(
            &rt,
            "const d = new Date(2026, 0, 1, 12, 0); d.setHours(9, 15, 0, 0); return d.toISOString()"
        ),
        json!("2026-01-01T14:15:00.000Z")
    );
}

#[test]
fn a_fixed_clock_in_ist_shifts_local_time_ahead_of_utc() {
    // 2026-01-01T12:00:00Z, five and a half hours ahead of UTC.
    const NOON: f64 = 1_767_268_800_000.0;
    let rt = Runtime::make().clock(FixedClock::with_offset(NOON, 19_800_000.0, "IST"));
    assert_eq!(
        run(&rt, "return new Date().getTimezoneOffset()"),
        json!(-330)
    );
    assert_eq!(
        run(
            &rt,
            "return [new Date().getHours(), new Date().getMinutes(), new Date().getDate()]"
        ),
        json!([17, 30, 1])
    );
    assert_eq!(
        run(&rt, "return new Date().toDateString()"),
        json!("Thu Jan 01 2026")
    );
    assert_eq!(
        run(&rt, "return new Date().toTimeString()"),
        json!("17:30:00 GMT+0530 (IST)")
    );
    // A local wall time of noon is 06:30Z.
    assert_eq!(
        run(&rt, "return new Date(2026, 0, 1, 12, 0).toISOString()"),
        json!("2026-01-01T06:30:00.000Z")
    );
    assert_eq!(
        run(&rt, "return Date.parse('2026-01-01T12:00:00')"),
        json!(1_767_249_000_000i64)
    );
    assert_eq!(
        run(&rt, "return Date.parse('Jan 1, 2026 12:00:00')"),
        json!(1_767_249_000_000i64)
    );
    assert_eq!(
        run(&rt, "return new Date('2026-01-01T12:00:00').toISOString()"),
        json!("2026-01-01T06:30:00.000Z")
    );
    // A local 09:15 set on a local-noon Date is 03:45Z.
    assert_eq!(
        run(
            &rt,
            "const d = new Date(2026, 0, 1, 12, 0); d.setHours(9, 15, 0, 0); return d.toISOString()"
        ),
        json!("2026-01-01T03:45:00.000Z")
    );
}

#[cfg(feature = "locale")]
#[test]
fn the_locale_forms_use_the_clocks_zone_unless_one_is_given() {
    let rt = Runtime::make().clock(FixedClock::with_offset(0.0, -18_000_000.0, "EST"));
    // The clock's offset is the zone of a Date with no `timeZone`, not the host's.
    assert_eq!(
        run(&rt, "return new Date(0).toLocaleString('en-US')"),
        json!("12/31/1969, 7:00:00 PM")
    );
    // An explicit `timeZone` still overrides it.
    assert_eq!(
        run(
            &rt,
            "return new Date(0).toLocaleString('en-US', { timeZone: 'UTC' })"
        ),
        json!("1/1/1970, 12:00:00 AM")
    );
}

#[test]
fn the_system_clock_reads_the_host_os_clock() {
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as f64;
    let rt = Runtime::make().clock(SystemClock);
    let now = run(&rt, "return Date.now()").as_f64().unwrap();
    let after = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as f64;
    assert!(
        now >= before - 5.0 && now <= after + 5.0,
        "now={now}, before={before}, after={after}"
    );
    let offset = run(&rt, "return new Date().getTimezoneOffset()")
        .as_f64()
        .unwrap();
    assert!(offset.is_finite());
}

/// A clock that advances by a fixed step on every reading, and whose zone is UTC.
struct SteppingClock {
    now: AtomicU64,
    step: u64,
}

impl ClockProvider for SteppingClock {
    fn now_ms(&self) -> Result<f64, String> {
        Ok(self.now.fetch_add(self.step, Ordering::Relaxed) as f64)
    }
}

#[test]
fn a_stepping_clock_moves_now_and_console_time_forward_deterministically() {
    // Every reading is another 4 ms.
    let rt = Runtime::make().clock(SteppingClock {
        now: AtomicU64::new(0),
        step: 4,
    });
    let values = run(&rt, "return [Date.now(), Date.now(), Date.now()]");
    let values = values.as_array().unwrap();
    let step = |a: &Json, b: &Json| b.as_f64().unwrap() - a.as_f64().unwrap();
    assert_eq!(step(&values[0], &values[1]), 4.0);
    assert_eq!(step(&values[1], &values[2]), 4.0);

    // console.time's two readings and one Date.now between them: 2 seconds, exactly.
    let rt = Runtime::make().clock(SteppingClock {
        now: AtomicU64::new(0),
        step: 1000,
    });
    let outcome =
        rt.execute("console.time('t'); const at = Date.now(); console.timeEnd('t'); return at");
    assert_eq!(outcome.log_lines(), vec!["t: 2.000s".to_owned()]);
    assert_eq!(outcome.json().unwrap(), json!(1000));
}

// 2026-04-01T00:00:00Z and 2026-11-01T00:00:00Z: the local zone's summer time.
const SUMMER_START: f64 = 1_775_001_600_000.0;
const SUMMER_END: f64 = 1_793_491_200_000.0;

/// A clock whose zone follows the instant: UTC+1 in winter, UTC+2 in summer.
struct DstClock(f64);

impl ClockProvider for DstClock {
    fn now_ms(&self) -> Result<f64, String> {
        Ok(self.0)
    }

    fn utc_offset_ms(&self, utc_ms: f64) -> (f64, String) {
        if (SUMMER_START..SUMMER_END).contains(&utc_ms) {
            (7_200_000.0, "CEST".into())
        } else {
            (3_600_000.0, "CET".into())
        }
    }
}

#[test]
fn a_clock_whose_offset_depends_on_the_instant_shifts_time_like_dst() {
    // 2026-01-15T12:00:00Z: winter, UTC+1.
    let winter = Runtime::make().clock(DstClock(1_768_478_400_000.0));
    assert_eq!(
        run(&winter, "return new Date().getTimezoneOffset()"),
        json!(-60)
    );
    assert_eq!(run(&winter, "return new Date().getHours()"), json!(13));
    assert_eq!(
        run(&winter, "return new Date().toTimeString()"),
        json!("13:00:00 GMT+0100 (CET)")
    );
    assert_eq!(
        run(&winter, "return new Date(2026, 0, 15, 12, 0).toISOString()"),
        json!("2026-01-15T11:00:00.000Z")
    );
    assert_eq!(
        run(&winter, "return Date.parse('2026-01-15T12:00:00')"),
        json!(1_768_474_800_000i64)
    );

    // 2026-07-15T12:00:00Z: summer, UTC+2.
    let summer = Runtime::make().clock(DstClock(1_784_116_800_000.0));
    assert_eq!(
        run(&summer, "return new Date().getTimezoneOffset()"),
        json!(-120)
    );
    assert_eq!(run(&summer, "return new Date().getHours()"), json!(14));
    assert_eq!(
        run(&summer, "return new Date().toTimeString()"),
        json!("14:00:00 GMT+0200 (CEST)")
    );
    assert_eq!(
        run(&summer, "return new Date(2026, 6, 15, 12, 0).toISOString()"),
        json!("2026-07-15T10:00:00.000Z")
    );
    assert_eq!(
        run(&summer, "return Date.parse('2026-07-15T12:00:00')"),
        json!(1_784_109_600_000i64)
    );
}

// ---------- ClockProvider: DisabledClock & failing clocks ----------

#[test]
fn a_disabled_clock_fails_current_time_reads_with_message_and_location() {
    const MESSAGE: &str = "E_NONDETERMINISTIC: clock disabled";
    let rt = Runtime::make().clock(DisabledClock::new(MESSAGE));

    // Uncaught failures produce a Diagnostic carrying the message and exact source line & column.
    let cases = [
        ("const a = 1;\nconst b = 2;\n  return Date.now();", (3, 10)),
        ("const a = 1;\nconst b = 2;\n  return new Date();", (3, 10)),
        ("const a = 1;\nconst b = 2;\n  return Date();", (3, 10)),
        (
            "const a = 1;\nconst b = 2;\n  return Date[\"now\"]();",
            (3, 10),
        ),
        ("const a = 1;\nconst b = 2;\n  console.time(\"x\");", (3, 3)),
    ];
    for (code, expected_loc) in cases {
        let diag = rt.execute(code).result.unwrap_err();
        let message = diag.message_lossy();
        assert!(message.contains(MESSAGE), "{code}: {message}");
        assert_eq!(diag.location, Some(expected_loc), "{code}: {diag:?}");
    }

    // JS try/catch catches the error cleanly.
    assert_eq!(
        run(
            &rt,
            "try { Date.now(); } catch (e) { return [e.name, e.message]; }"
        ),
        json!(["Error", MESSAGE])
    );
    assert_eq!(thrown(&rt, "new Date()"), json!(["Error", MESSAGE]));
    assert_eq!(thrown(&rt, "Date()"), json!(["Error", MESSAGE]));
    assert_eq!(thrown(&rt, "Date[\"now\"]()"), json!(["Error", MESSAGE]));
    assert_eq!(
        thrown_code(&rt, "console.time(\"x\");"),
        json!(["Error", MESSAGE])
    );
}

#[test]
fn a_disabled_clock_allows_deterministic_dates_in_utc() {
    let rt = Runtime::make().clock(DisabledClock::new("E_NONDETERMINISTIC: clock disabled"));
    assert_eq!(
        run(
            &rt,
            r#"
            const epoch = new Date(0);
            const iso = new Date("2026-01-01T00:00:00Z");
            return [
                epoch.toISOString(),
                epoch.getTimezoneOffset(),
                epoch.toTimeString(),
                iso.toISOString(),
                Date.UTC(2026, 0, 1),
                Date.parse("2026-01-01T00:00:00Z"),
            ];
            "#
        ),
        json!([
            "1970-01-01T00:00:00.000Z",
            0,
            "00:00:00 GMT+0000 (Coordinated Universal Time)",
            "2026-01-01T00:00:00.000Z",
            1_767_225_600_000i64,
            1_767_225_600_000i64
        ])
    );
}

/// A clock that succeeds once with `first_ms` and fails every subsequent read.
struct OneShotClock {
    first_ms: f64,
    reads: AtomicU64,
}

impl ClockProvider for OneShotClock {
    fn now_ms(&self) -> Result<f64, String> {
        if self.reads.fetch_add(1, Ordering::Relaxed) == 0 {
            Ok(self.first_ms)
        } else {
            Err("clock budget exhausted".into())
        }
    }
}

#[test]
fn a_clock_that_succeeds_once_then_fails_propagates_the_second_error() {
    let rt = Runtime::make().clock(OneShotClock {
        first_ms: 42_000.0,
        reads: AtomicU64::new(0),
    });
    assert_eq!(
        run(
            &rt,
            r#"
            const first = Date.now();
            let second;
            try {
                Date.now();
            } catch (e) {
                second = [e.name, e.message];
            }
            return [first, second];
            "#
        ),
        json!([42_000, ["Error", "clock budget exhausted"]])
    );

    // console.time succeeds on the first reading, then console.timeEnd fails on the second.
    let rt = Runtime::make().clock(OneShotClock {
        first_ms: 1000.0,
        reads: AtomicU64::new(0),
    });
    let diag = rt
        .execute("console.time(\"t\");\nconsole.timeEnd(\"t\");")
        .result
        .unwrap_err();
    assert!(
        diag.message_lossy().contains("clock budget exhausted"),
        "{diag:?}"
    );
    assert_eq!(diag.location, Some((2, 1)), "{diag:?}");
}

// ---------- ClockProvider across suspend, resume and sessions ----------

/// `rt` with `wait`: when `started` is given it never settles and says it was entered; otherwise it settles at once.
fn with_wait(rt: Runtime, started: Option<mpsc::Sender<()>>) -> Runtime {
    rt.globals(move |_| {
        let started = started.clone();
        [(
            "wait",
            HostFunction::new_async(move |_, _| {
                let started = started.clone();
                async move {
                    match started {
                        Some(s) => {
                            let _ = s.send(());
                            std::future::pending().await
                        }
                        None => Ok(HostValue::Undefined),
                    }
                }
            })
            .idempotent(),
        )]
    })
}

/// Runs `code` on `rt` with a `wait` that never settles, and suspends it there.
fn suspend_at_wait(rt: impl FnOnce() -> Runtime, code: &str) -> Snapshot {
    let (started, ready) = mpsc::channel();
    let saving = with_wait(rt(), Some(started));
    let program = saving.program(code, &ProgramOptions::new());
    let suspender = program.suspender();
    let outcome = std::thread::scope(|s| {
        s.spawn(move || {
            ready.recv().unwrap();
            for _ in 0..1000 {
                match suspender.suspend(None) {
                    Err(e) if !e.running.is_empty() => std::thread::sleep(Duration::from_millis(1)),
                    _ => break,
                }
            }
        });
        program.run_resumable().unwrap()
    });
    let RunOutcome::Suspended(suspended) = outcome else {
        panic!("the run ended");
    };
    suspended.state
}

#[test]
fn a_resumed_run_reads_the_resuming_runtimes_clock_and_keeps_old_dates() {
    // 1970-01-01T00:00:01Z saved under UTC; resumed at 1970-01-01T00:00:05Z under UTC+1 (CET).
    const CODE: &str = "\
        const d = new Date(1000); \
        const before = [Date.now(), d.getTime(), d.getHours(), d.getTimezoneOffset(), new Date().toISOString()]; \
        await wait(); \
        const afterNow = new Date(); \
        return [before, Date.now(), d.getTime(), d.getHours(), d.getTimezoneOffset(), afterNow.getHours(), afterNow.toTimeString(), afterNow.toISOString()]";
    let state = suspend_at_wait(|| Runtime::make().clock(FixedClock::utc(1000.0)), CODE);
    let resuming = with_wait(
        Runtime::make().clock(FixedClock::with_offset(5000.0, 3_600_000.0, "CET")),
        None,
    );
    let outcome = resuming.resume(&state).unwrap().run().unwrap();
    assert_eq!(
        outcome.json().unwrap(),
        json!([
            [1000, 1000, 0, 0, "1970-01-01T00:00:01.000Z"],
            5000,
            1000,
            1,
            -60,
            1,
            "01:00:05 GMT+0100 (CET)",
            "1970-01-01T00:00:05.000Z"
        ])
    );
}

#[test]
fn clock_edge_cases_clip_now_and_clamp_non_finite_or_extreme_offsets() {
    // Fractional now_ms clips consistently across Date.now(), new Date(), and Date().
    let frac = Runtime::make().clock(FixedClock::utc(1_700_000_000_000.9));
    assert_eq!(
        run(
            &frac,
            "return [Date.now(), new Date().getTime(), Date.now() === new Date().getTime(), Date()]"
        ),
        json!([
            1_700_000_000_000i64,
            1_700_000_000_000i64,
            true,
            "2023-11-14T22:13:20.000Z"
        ])
    );

    // NaN / out-of-range now_ms never panics and yields Invalid Date / NaN consistently.
    for ms in [f64::NAN, 1e300] {
        let rt = Runtime::make().clock(FixedClock::utc(ms));
        assert_eq!(
            run(
                &rt,
                "return [Number.isNaN(Date.now()), Number.isNaN(new Date().getTime()), Date()]"
            ),
            json!([true, true, "Invalid Date"])
        );
    }

    // Non-finite offset falls back to UTC across both Date and locale formatting without panicking.
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let rt = Runtime::make().clock(FixedClock::with_offset(0.0, bad, "BAD"));
        assert_eq!(
            run(
                &rt,
                "const d = new Date(0); return [d.getTimezoneOffset(), d.getHours(), d.toTimeString()]"
            ),
            json!([0, 0, "00:00:00 GMT+0000 (Coordinated Universal Time)"])
        );
        #[cfg(feature = "locale")]
        assert_eq!(
            run(&rt, "return new Date(0).toLocaleString('en-US')"),
            json!("1/1/1970, 12:00:00 AM")
        );
    }

    // Extreme finite offset is clamped to ±18:00:00 so civil_from_days and ICU4X agree and never panic.
    let huge = Runtime::make().clock(FixedClock::with_offset(0.0, f64::MAX, "MAX"));
    assert_eq!(
        run(
            &huge,
            "const d = new Date(0); return [d.getFullYear(), d.getMonth(), d.getDate(), d.getHours(), d.getMinutes(), d.getSeconds()]"
        ),
        json!([1970, 0, 1, 18, 0, 0])
    );
    #[cfg(feature = "locale")]
    assert_eq!(
        run(&huge, "return new Date(0).toLocaleString('en-US')"),
        json!("1/1/1970, 6:00:00 PM")
    );
}

#[test]
fn a_session_restored_under_another_clock_uses_it() {
    let saving = Runtime::make().clock(FixedClock::utc(1000.0));
    let (mut session, init) = saving.session(
        "return { now: () => Date.now(), stamp: () => new Date().toISOString() };",
        &ProgramOptions::new(),
    );
    assert!(init.result.is_ok(), "{:?}", init.result);
    assert_eq!(session.call("now", &[]).json().unwrap(), json!(1000));
    assert_eq!(
        session.call("stamp", &[]).json().unwrap(),
        json!("1970-01-01T00:00:01.000Z")
    );

    let state = from_bytes(&to_bytes(&session.save().unwrap())).unwrap();
    let restoring = Runtime::make().clock(FixedClock::with_offset(5000.0, 3_600_000.0, "CET"));
    let mut restored = restoring.restore_session(&state).unwrap();
    assert_eq!(restored.call("now", &[]).json().unwrap(), json!(5000));
    assert_eq!(
        restored.call("stamp", &[]).json().unwrap(),
        json!("1970-01-01T00:00:05.000Z")
    );
}

#[test]
fn a_live_session_reads_the_runtimes_clock() {
    let rt = Runtime::make().clock(FixedClock::with_offset(1_234_567.0, 19_800_000.0, "IST"));
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    session
        .enter(|ctx| {
            let now = ctx
                .eval_module("return Date.now()", "now.js")
                .unwrap()
                .as_f64();
            assert_eq!(now, Some(1_234_567.0));
            let offset = ctx
                .eval_module("return new Date(0).getTimezoneOffset()", "tz.js")
                .unwrap()
                .as_f64();
            assert_eq!(offset, Some(-330.0));
            let time = ctx
                .eval_module("return new Date(0).toTimeString()", "time.js")
                .unwrap();
            assert_eq!(ctx.text(time).as_deref(), Some("05:30:00 GMT+0530 (IST)"));
        })
        .unwrap();
}

// ---------- RandomProvider: SeededRandom ----------

/// The same sequence of every random form.
fn random_sequence(rt: &Runtime) -> Json {
    run(
        rt,
        r#"
        const bytes = crypto.getRandomValues(new Uint8Array(8));
        return [Math.random(), Math.random(), crypto.randomUUID(), Array.from(bytes), Math.random()];
        "#,
    )
}

#[test]
fn the_same_seed_gives_bit_identical_randomness_in_independent_runtimes() {
    let a = Runtime::make().random(SeededRandom::new(7));
    let b = Runtime::make().random(SeededRandom::new(7));
    let sequence = random_sequence(&a);
    assert_eq!(sequence, random_sequence(&b));

    // A different seed gives a different sequence.
    let c = Runtime::make().random(SeededRandom::new(8));
    assert_ne!(sequence, random_sequence(&c));
}

#[test]
fn seed_zero_is_not_degenerate_and_makes_valid_v4_uuids() {
    let rt = Runtime::make().random(SeededRandom::new(0));
    let values = run(
        &rt,
        "return [Math.random(), Math.random(), Math.random(), Math.random()]",
    );
    let values = values.as_array().unwrap();
    let mut distinct = std::collections::HashSet::new();
    for value in values {
        let number = value.as_f64().unwrap();
        assert!((0.0..1.0).contains(&number), "{number}");
        distinct.insert(number.to_bits());
    }
    assert!(distinct.len() > 1, "{values:?}");

    let ids = run(
        &rt,
        "return [crypto.randomUUID(), crypto.randomUUID(), crypto.randomUUID()]",
    );
    let ids = ids.as_array().unwrap();
    let mut unique = std::collections::HashSet::new();
    for id in ids {
        let id = id.as_str().unwrap();
        assert_eq!(id.len(), 36, "{id}");
        for (i, ch) in id.chars().enumerate() {
            if [8, 13, 18, 23].contains(&i) {
                assert_eq!(ch, '-', "{id}");
            } else {
                assert!(ch.is_ascii_hexdigit(), "{id}");
            }
        }
        assert_eq!(id.as_bytes()[14], b'4', "not v4: {id}");
        assert!(
            matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'),
            "bad variant: {id}"
        );
        unique.insert(id.to_owned());
    }
    assert_eq!(unique.len(), 3);
}

/// Every integer typed array form of the same sequence.
fn typed_sequence(rt: &Runtime) -> Json {
    run(
        rt,
        r#"
        return [
            Array.from(crypto.getRandomValues(new Uint8Array(5))),
            Array.from(crypto.getRandomValues(new Int16Array(3))),
            Array.from(crypto.getRandomValues(new Uint32Array(2))),
            Array.from(crypto.getRandomValues(new BigUint64Array(2)), x => x.toString()),
        ];
        "#,
    )
}

#[test]
fn get_random_values_fills_each_integer_typed_array_deterministically() {
    let a = Runtime::make().random(SeededRandom::new(11));
    let b = Runtime::make().random(SeededRandom::new(11));
    let sequence = typed_sequence(&a);
    assert_eq!(sequence, typed_sequence(&b));

    // A subview writes its own bytes only.
    assert_eq!(
        run(
            &a,
            r#"
            const buf = new Uint8Array(16).fill(7);
            const view = new Uint8Array(buf.buffer, 4, 8);
            const returned = crypto.getRandomValues(view);
            const outside = [...buf.slice(0, 4), ...buf.slice(12)].every(b => b === 7);
            return [outside, returned === view, view.length, buf.length];
            "#
        ),
        json!([true, true, 8, 16])
    );

    // An empty view is accepted and returned as it is.
    assert_eq!(
        run(
            &a,
            "const e = new Uint8Array(0); const r = crypto.getRandomValues(e); return [r === e, e.length]"
        ),
        json!([true, 0])
    );
}

#[test]
fn get_random_values_still_refuses_a_float_array() {
    for rt in [
        Runtime::make().random(SeededRandom::new(3)),
        Runtime::make().random(DisabledRandom::new("disabled")),
    ] {
        assert_eq!(
            thrown(&rt, "crypto.getRandomValues(new Float32Array(4))"),
            json!([
                "TypeError",
                "crypto.getRandomValues expects an integer typed array, received a Float32Array."
            ])
        );
    }
}

// ---------- RandomProvider: DisabledRandom ----------

#[test]
fn a_disabled_source_fails_every_random_form_with_its_message() {
    const MESSAGE: &str = "E_NONDETERMINISTIC: random disabled";
    let rt = Runtime::make().random(DisabledRandom::new(MESSAGE));
    let expected = json!(["Error", MESSAGE]);
    assert_eq!(thrown(&rt, "Math.random()"), expected);
    assert_eq!(thrown(&rt, "Math[\"random\"]()"), expected);
    assert_eq!(
        thrown_code(&rt, "const r = Math.random; return r()"),
        expected
    );
    assert_eq!(thrown(&rt, "crypto.randomUUID()"), expected);
    assert_eq!(
        thrown(&rt, "crypto.getRandomValues(new Uint8Array(8))"),
        expected
    );
    assert_eq!(
        thrown(&rt, "crypto.getRandomValues(new Uint8Array(0))"),
        expected
    );
}

// ---------- RandomProvider: a host's own ----------

/// Bytes that depend only on their index in the call.
struct PatternedRandom;

impl RandomProvider for PatternedRandom {
    fn fill_bytes(&self, out: &mut [u8]) -> Result<(), String> {
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(37).wrapping_add(11);
        }
        Ok(())
    }
}

#[test]
fn math_random_derives_its_number_from_fill_bytes_by_default() {
    let rt = Runtime::make().random(PatternedRandom);
    let mut bytes = [0u8; 8];
    PatternedRandom.fill_bytes(&mut bytes).unwrap();
    let expected = ((u64::from_le_bytes(bytes) >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
    assert_eq!(run(&rt, "return Math.random()"), json!(expected));

    // The same bytes reach a typed array.
    let mut sixteen = [0u8; 16];
    PatternedRandom.fill_bytes(&mut sixteen).unwrap();
    assert_eq!(
        run(
            &rt,
            "return Array.from(crypto.getRandomValues(new Uint8Array(16)))"
        ),
        json!(sixteen)
    );
}

/// A source that only answers `next_f64`.
struct OnlyNextF64;

impl RandomProvider for OnlyNextF64 {
    fn fill_bytes(&self, _: &mut [u8]) -> Result<(), String> {
        Err("no bytes here".into())
    }

    fn next_f64(&self) -> Result<f64, String> {
        Ok(0.25)
    }
}

#[test]
fn a_custom_next_f64_overrides_the_derived_one() {
    let rt = Runtime::make().random(OnlyNextF64);
    assert_eq!(run(&rt, "return Math.random()"), json!(0.25));
    // The byte forms still call `fill_bytes`, and its error reaches the program.
    assert_eq!(
        thrown(&rt, "crypto.randomUUID()"),
        json!(["Error", "no bytes here"])
    );
    assert_eq!(
        thrown(&rt, "crypto.getRandomValues(new Uint8Array(4))"),
        json!(["Error", "no bytes here"])
    );
}

/// A source whose bytes always fail.
struct FailingRandom;

impl RandomProvider for FailingRandom {
    fn fill_bytes(&self, _: &mut [u8]) -> Result<(), String> {
        Err("entropy pool empty".into())
    }
}

#[test]
fn a_failing_fill_bytes_reaches_math_random_and_the_byte_forms() {
    let rt = Runtime::make().random(FailingRandom);
    assert_eq!(
        thrown(&rt, "Math.random()"),
        json!(["Error", "entropy pool empty"])
    );
    assert_eq!(
        thrown(&rt, "crypto.randomUUID()"),
        json!(["Error", "entropy pool empty"])
    );
    assert_eq!(
        thrown(&rt, "crypto.getRandomValues(new Uint8Array(6))"),
        json!(["Error", "entropy pool empty"])
    );
}

// ---------- RandomProvider across suspend, resume and sessions ----------

#[test]
fn a_resumed_run_uses_the_resuming_runtimes_randomness() {
    const CODE: &str = "const before = Math.random(); await wait(); return [before, Math.random()]";
    let state = suspend_at_wait(|| Runtime::make().random(SeededRandom::new(1)), CODE);
    let expected = json!([
        SeededRandom::new(1).next_f64().unwrap(),
        SeededRandom::new(2).next_f64().unwrap()
    ]);
    let outcome = with_wait(Runtime::make().random(SeededRandom::new(2)), None)
        .resume(&state)
        .unwrap()
        .run()
        .unwrap();
    assert_eq!(outcome.json().unwrap(), expected);

    // A disabled source at resume fails the next draw, `before` intact.
    let outcome = with_wait(
        Runtime::make().random(DisabledRandom::new("E_NONDETERMINISTIC: random disabled")),
        None,
    )
    .resume(&state)
    .unwrap()
    .run()
    .unwrap();
    let message = outcome.result.unwrap_err().message_lossy();
    assert!(
        message.contains("E_NONDETERMINISTIC: random disabled"),
        "{message}"
    );
}

#[test]
fn a_session_restored_under_another_random_source_uses_it() {
    let saving = Runtime::make().random(SeededRandom::new(1));
    let (mut session, init) = saving.session(
        "return { roll: () => Math.random() };",
        &ProgramOptions::new(),
    );
    assert!(init.result.is_ok(), "{:?}", init.result);
    assert_eq!(
        session.call("roll", &[]).json().unwrap(),
        json!(SeededRandom::new(1).next_f64().unwrap())
    );

    let state = from_bytes(&to_bytes(&session.save().unwrap())).unwrap();
    let restoring = Runtime::make().random(SeededRandom::new(2));
    let mut restored = restoring.restore_session(&state).unwrap();
    assert_eq!(
        restored.call("roll", &[]).json().unwrap(),
        json!(SeededRandom::new(2).next_f64().unwrap())
    );
}

#[test]
fn a_live_session_uses_the_runtimes_random_source() {
    let rt = Runtime::make().random(SeededRandom::new(9));
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let next = session
        .enter(|ctx| {
            ctx.eval_module("return Math.random()", "rand.js")
                .unwrap()
                .as_f64()
        })
        .unwrap();
    assert_eq!(next, Some(SeededRandom::new(9).next_f64().unwrap()));
}

// ---------- std:* module resolution and diagnostics ----------

#[test]
fn an_ungranted_std_module_says_the_runtime_lacks_it() {
    let rt = Runtime::make();
    let cases = [
        (r#"import fs from "std:fs"; return fs"#, "std:fs"),
        (
            r#"import { fetch } from "std:fetch"; return fetch"#,
            "std:fetch",
        ),
        (r#"import * as c from "std:crypto"; return c"#, "std:crypto"),
        (r#"return require("std:env")"#, "std:env"),
        (r#"return require("std:fs/promises")"#, "std:fs/promises"),
    ];
    for (code, specifier) in cases {
        let message = failure(&rt, code);
        let expected =
            format!("Error: Cannot import \"{specifier}\": this runtime doesn't provide it.");
        assert!(message.starts_with(&expected), "{code}: {message}");
        assert!(
            !message.contains("packages can't be installed here."),
            "{code}: {message}"
        );
    }
}

#[test]
fn an_empty_std_suffix_and_a_plain_package_still_say_packages() {
    let rt = Runtime::make();
    for (code, specifier) in [
        (r#"return require("std:")"#, "std:"),
        (r#"return require("lodash")"#, "lodash"),
    ] {
        let message = failure(&rt, code);
        let expected =
            format!("Error: Cannot import \"{specifier}\": packages can't be installed here.");
        assert!(message.starts_with(&expected), "{code}: {message}");
        assert!(
            !message.contains("this runtime doesn't provide it."),
            "{code}: {message}"
        );
    }
}

#[test]
fn a_granted_std_module_loads_its_host_global_every_way() {
    let rt = Runtime::make()
        .globals(|_| {
            [
                (
                    "fs",
                    HostValue::object([
                        ("tag", HostValue::from("fs")),
                        (
                            "read",
                            HostFunction::new(|args, _| {
                                HostValue::from(format!(
                                    "read {}",
                                    args.first().and_then(|v| v.as_str()).unwrap_or_default()
                                ))
                            })
                            .into(),
                        ),
                    ]),
                ),
                (
                    "fetch",
                    HostFunction::new(|args, _| {
                        HostValue::from(format!(
                            "fetched {}",
                            args.first().and_then(|v| v.as_str()).unwrap_or_default()
                        ))
                    })
                    .into(),
                ),
            ]
        })
        .modules([("std:fs", "fs"), ("std:fetch", "fetch")]);
    assert_eq!(
        run(
            &rt,
            r#"
            import fs from "std:fs";
            import { read } from "std:fs";
            import * as fsNs from "std:fs";
            const required = require("std:fs");
            const fetched = (await import("std:fetch")).default;
            return [
                fs.tag,
                read("a"),
                fsNs.read("b"),
                required === fs,
                fsNs.default === fs,
                fetched("c")
            ];
            "#
        ),
        json!(["fs", "read a", "read b", true, true, "fetched c"])
    );
}

#[test]
fn a_mapped_std_module_without_its_global_is_still_missing() {
    let rt = Runtime::make().modules([("std:fs", "fs")]);
    let message = failure(&rt, r#"import fs from "std:fs"; return fs"#);
    assert!(
        message.starts_with("Error: Cannot import \"std:fs\": this runtime doesn't provide it."),
        "{message}"
    );
    // The same through `require`.
    let message = failure(&rt, r#"return require("std:fs")"#);
    assert!(
        message.starts_with("Error: Cannot import \"std:fs\": this runtime doesn't provide it."),
        "{message}"
    );
}
