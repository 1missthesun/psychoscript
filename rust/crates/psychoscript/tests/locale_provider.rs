//! A host's locale provider (`Runtime::locale`): it formats and compares instead of the default, with or without the
//! `locale` feature, while PsychoScript still reads and validates the locales and options; it checks a time zone itself
//! and fails with a RangeError; and a resumed run uses the resuming runtime's.

#![cfg(feature = "compiler")]

use std::cmp::Ordering;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use psychoscript::locale::{
    CollatorOptions, DateKind, DateOptions, Digits, FallbackLocale, Grouping, LocaleProvider,
    Month, NumberOptions, Numeric, Sensitivity, Width,
};
use psychoscript::{
    HostFunction, HostString, HostValue, Json, ProgramOptions, RunOutcome, Runtime,
};
use serde_json::json;

/// What a provider was called with.
#[derive(Debug)]
enum Call {
    Date(f64, Vec<String>, DateOptions),
    Number(Numeric, Vec<String>, NumberOptions),
    Compare(String, String, Vec<String>, Option<CollatorOptions>),
}

/// A provider that records its calls and answers recognizably: a string naming the call, and the reverse order. It
/// knows the time zones `UTC` and `Mars/Olympus`, and refuses the locale `zxx`.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<Call>>>);

impl Recorder {
    fn calls(&self) -> Vec<Call> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl LocaleProvider for Recorder {
    fn format_date(
        &self,
        time: f64,
        locales: &[String],
        options: &DateOptions,
    ) -> Result<String, String> {
        let kind = options.kind;
        self.0
            .lock()
            .unwrap()
            .push(Call::Date(time, locales.to_vec(), options.clone()));
        match options.time_zone.as_deref() {
            None | Some("UTC" | "Mars/Olympus") => Ok(format!("date {time} {kind:?}")),
            Some(zone) => Err(format!("no such zone here: {zone}")),
        }
    }

    fn format_number(
        &self,
        number: &Numeric,
        locales: &[String],
        options: &NumberOptions,
    ) -> Result<String, String> {
        self.0.lock().unwrap().push(Call::Number(
            number.clone(),
            locales.to_vec(),
            options.clone(),
        ));
        if locales.first().is_some_and(|l| l == "zxx") {
            return Err("zxx can't format numbers".into());
        }
        Ok(match number {
            Numeric::Number(x) => format!("number {x}"),
            Numeric::BigInt(digits) => format!("bigint {digits}"),
        })
    }

    fn compare(
        &self,
        a: &HostString,
        b: &HostString,
        locales: &[String],
        options: Option<&CollatorOptions>,
    ) -> Result<Ordering, String> {
        self.0.lock().unwrap().push(Call::Compare(
            a.to_string(),
            b.to_string(),
            locales.to_vec(),
            options.cloned(),
        ));
        if locales.first().is_some_and(|l| l == "zxx") {
            return Err("zxx can't collate".into());
        }
        Ok(b.to_string().cmp(&a.to_string()))
    }
}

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

#[test]
fn a_host_provider_formats_and_compares() {
    let recorder = Recorder::default();
    let rt = Runtime::make().locale(recorder.clone());

    assert_eq!(
        run(
            &rt,
            "return new Date(0).toLocaleDateString('de-DE', { month: 'long' })"
        ),
        json!("date 0 Date")
    );
    let [Call::Date(0.0, locales, options)] = &recorder.calls()[..] else {
        panic!("one date call")
    };
    assert_eq!(locales, &["de-DE"]);
    assert_eq!(
        options,
        &DateOptions {
            kind: DateKind::Date,
            month: Some(Month::Long),
            ..DateOptions::default()
        }
    );

    // The method's defaults are filled in.
    assert_eq!(
        run(
            &rt,
            "return new Date(86400000).toLocaleString(['fr', 'en'], { weekday: 'short', hour12: true })"
        ),
        json!("date 86400000 DateTime")
    );
    let [Call::Date(_, locales, options)] = &recorder.calls()[..] else {
        panic!("one date call")
    };
    assert_eq!(locales, &["fr", "en"]);
    assert_eq!(
        options,
        &DateOptions {
            kind: DateKind::DateTime,
            hour12: Some(true),
            weekday: Some(Width::Short),
            ..DateOptions::default()
        }
    );
    assert_eq!(
        run(&rt, "return new Date(0).toLocaleTimeString()"),
        json!("date 0 Time")
    );
    let [Call::Date(_, locales, options)] = &recorder.calls()[..] else {
        panic!("one date call")
    };
    assert!(locales.is_empty());
    assert_eq!(
        (options.year, options.hour, options.minute, options.second),
        (
            None,
            Some(Digits::Numeric),
            Some(Digits::Numeric),
            Some(Digits::Numeric)
        )
    );

    // An invalid Date reads "Invalid Date" without a call.
    assert_eq!(
        run(&rt, "return new Date(NaN).toLocaleString('de')"),
        json!("Invalid Date")
    );
    assert!(recorder.calls().is_empty());

    assert_eq!(
        run(
            &rt,
            "return (1234.5).toLocaleString('de', { useGrouping: false, maximumFractionDigits: 1 })"
        ),
        json!("number 1234.5")
    );
    let [Call::Number(Numeric::Number(1234.5), locales, options)] = &recorder.calls()[..] else {
        panic!("one number call")
    };
    assert_eq!(locales, &["de"]);
    assert_eq!(
        (options.use_grouping, options.maximum_fraction_digits),
        (Grouping::Never, 1)
    );
    assert_eq!(
        run(&rt, "return (-12n).toLocaleString()"),
        json!("bigint -12")
    );
    assert!(
        matches!(&recorder.calls()[..], [Call::Number(Numeric::BigInt(d), _, _)] if d == "-12")
    );
    assert_eq!(
        run(&rt, "return [1, 2].toLocaleString()"),
        json!("number 1,number 2")
    );
    recorder.calls();

    assert_eq!(run(&rt, "return 'a'.localeCompare('b')"), json!(1));
    let [Call::Compare(a, b, locales, None)] = &recorder.calls()[..] else {
        panic!("one compare call without options")
    };
    assert_eq!((a.as_str(), b.as_str()), ("a", "b"));
    assert!(locales.is_empty());
    assert_eq!(
        run(
            &rt,
            "return 'a'.localeCompare('b', 'sv', { sensitivity: 'base' })"
        ),
        json!(1)
    );
    let [Call::Compare(_, _, locales, Some(options))] = &recorder.calls()[..] else {
        panic!("one compare call with options")
    };
    assert_eq!(locales, &["sv"]);
    assert_eq!(options.sensitivity, Some(Sensitivity::Base));
}

#[test]
fn psychoscript_throws_the_option_errors_whatever_the_provider() {
    let recorder = Recorder::default();
    let rt = Runtime::make().locale(recorder.clone());
    let cases = [
        (
            "new Date(0).toLocaleString('en', { weekday: 'bogus' })",
            json!([
                "RangeError",
                "weekday must be \"narrow\", \"short\", or \"long\""
            ]),
        ),
        (
            "new Date(0).toLocaleTimeString('en', { dateStyle: 'short' })",
            json!([
                "TypeError",
                "dateStyle is specified while formatting time is requested"
            ]),
        ),
        (
            "new Date(0).toLocaleString('not a tag')",
            json!(["RangeError", "invalid language tag: not a tag"]),
        ),
        (
            "new Date(0).toLocaleString(null)",
            json!(["TypeError", "Cannot convert undefined or null to object."]),
        ),
        (
            "(1).toLocaleString('en', { style: 'bogus' })",
            json!([
                "RangeError",
                "style must be either \"decimal\", \"percent\", \"currency\", or \"unit\""
            ]),
        ),
        (
            "(1).toLocaleString('en', { style: 'percent' })",
            json!([
                "RangeError",
                "Number.prototype.toLocaleString: style \"percent\" is not supported in the Rust implementation, only \"decimal\"; format the number yourself, e.g. with toFixed"
            ]),
        ),
        (
            "(1n).toLocaleString('en', { minimumFractionDigits: 200 })",
            json!(["RangeError", "minimumFractionDigits is out of range"]),
        ),
        (
            "'a'.localeCompare('b', 'en', { sensitivity: 'bogus' })",
            json!([
                "RangeError",
                "String.localeCompare: sensitivity must be either \"base\", \"accent\", \"case\", or \"variant\""
            ]),
        ),
        (
            "'a'.localeCompare('b', ['en_US'])",
            json!([
                "RangeError",
                "String.localeCompare: invalid language tag: en_US"
            ]),
        ),
    ];
    for (expr, error) in cases {
        assert_eq!(thrown(&rt, expr), error, "{expr}");
        // The same as the built-in ICU4X provider throws.
        #[cfg(feature = "locale")]
        assert_eq!(thrown(&Runtime::make(), expr), error, "{expr}");
    }
    assert!(recorder.calls().is_empty());
}

#[test]
fn a_host_provider_checks_the_time_zone_and_fails_with_a_range_error() {
    let recorder = Recorder::default();
    let rt = Runtime::make().locale(recorder.clone());
    // The name reaches the provider unchecked, even one no zone data has.
    assert_eq!(
        run(
            &rt,
            "return new Date(0).toLocaleString('en', { timeZone: 'Mars/Olympus' })"
        ),
        json!("date 0 DateTime")
    );
    let [Call::Date(_, _, options)] = &recorder.calls()[..] else {
        panic!("one date call")
    };
    assert_eq!(options.time_zone.as_deref(), Some("Mars/Olympus"));
    // What only the provider knows, it refuses: a RangeError with its message.
    assert_eq!(
        thrown(
            &rt,
            "new Date(0).toLocaleString('en', { timeZone: 'Nowhere/Bogus' })"
        ),
        json!(["RangeError", "no such zone here: Nowhere/Bogus"])
    );
    assert_eq!(
        thrown(&rt, "(1).toLocaleString('zxx')"),
        json!(["RangeError", "zxx can't format numbers"])
    );
    assert_eq!(
        thrown(&rt, "'a'.localeCompare('b', 'zxx')"),
        json!(["RangeError", "zxx can't collate"])
    );
    // An invalid Date reads "Invalid Date" without a call, whatever the zone.
    assert_eq!(
        run(
            &rt,
            "return new Date(NaN).toLocaleString('en', { timeZone: 'Nowhere/Bogus' })"
        ),
        json!("Invalid Date")
    );
    recorder.calls();
    // The default checks the zone against its data, even for an invalid Date, as before.
    #[cfg(feature = "locale")]
    assert_eq!(
        thrown(
            &Runtime::make(),
            "new Date(NaN).toLocaleString('en', { timeZone: 'Nowhere/Bogus' })"
        ),
        json!(["RangeError", "invalid time zone: Nowhere/Bogus"])
    );
}

#[test]
fn the_defaults_are_unchanged() {
    let rt = Runtime::make();
    #[cfg(feature = "locale")]
    {
        assert_eq!(
            run(&rt, "return (1234.5).toLocaleString('en-US')"),
            json!("1,234.5")
        );
        assert_eq!(
            run(
                &rt,
                "return new Date(0).toLocaleString('en-US', { timeZone: 'UTC' })"
            ),
            json!("1/1/1970, 12:00:00 AM")
        );
        assert_eq!(run(&rt, "return 'a'.localeCompare('B')"), json!(-1));
    }
    #[cfg(not(feature = "locale"))]
    {
        assert_eq!(
            run(&rt, "return (1234.5).toLocaleString('en-US')"),
            json!("1234.5")
        );
        assert_eq!(
            run(
                &rt,
                "return new Date(0).toLocaleString('en-US', { timeZone: 'UTC' })"
            ),
            json!("1970-01-01T00:00:00.000Z")
        );
        assert_eq!(run(&rt, "return 'a'.localeCompare('B')"), json!(1));
    }
    // `FallbackLocale` set by the host formats as the build without the feature, after the options are validated.
    let fallback = Runtime::make().locale(FallbackLocale);
    assert_eq!(
        run(
            &fallback,
            "return [new Date(0).toLocaleString('de', { timeZone: 'UTC' }), new Date(0).toLocaleDateString(), new Date(0).toLocaleTimeString(), (1234.5).toLocaleString('de'), 'a'.localeCompare('B', 'de')]"
        ),
        json!([
            "1970-01-01T00:00:00.000Z",
            "1970-01-01",
            "00:00:00.000Z",
            "1234.5",
            1
        ])
    );
    assert_eq!(
        thrown(&fallback, "(1).toLocaleString('en', { style: 'bogus' })")[0],
        json!("RangeError")
    );
}

#[test]
fn a_resumed_run_uses_the_resuming_runtimes_provider() {
    let (started, ready) = mpsc::channel();
    let saving = Runtime::make()
        .locale(Recorder::default())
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
    let program = saving.program(
        "await wait(); return (1).toLocaleString()",
        &ProgramOptions::new(),
    );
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
        panic!("the run ended")
    };
    let resuming = Runtime::make().locale(FallbackLocale).globals(|_| {
        [(
            "wait",
            HostFunction::new_async(|_, _| async { Ok(HostValue::Undefined) }).idempotent(),
        )]
    });
    let outcome = resuming.resume(&suspended.state).unwrap().run().unwrap();
    assert_eq!(outcome.json().unwrap(), json!("1"));
}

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
fn suspend_at_wait(rt: impl FnOnce() -> Runtime, code: &str) -> psychoscript::Snapshot {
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
        panic!("the run ended")
    };
    suspended.state
}

#[test]
fn a_state_resumes_under_any_provider_and_keeps_what_it_formatted() {
    // The default (ICU with `locale`, else none), the build without `locale`'s, and a host's own.
    let providers: [fn() -> Runtime; 3] = [
        Runtime::make,
        || Runtime::make().locale(FallbackLocale),
        || Runtime::make().locale(Recorder::default()),
    ];
    const BEFORE: &str = "(1234.5).toLocaleString('en-US')";
    const AFTER: &str = "new Date(0).toLocaleString('en-US', { timeZone: 'UTC' })";
    let code = format!(
        "const o = {{ n: 41, list: [1, 'two'] }}; const d = new Date(0); const before = {BEFORE}; \
         await wait(); o.n++; return [o, d.getTime(), before, {AFTER}]"
    );
    let formatted = |rt: fn() -> Runtime, expr: &str| {
        rt().execute(format!("return {expr}").as_str())
            .result
            .unwrap()
            .to_json()
    };
    for saving in providers {
        let state = suspend_at_wait(saving, &code);
        for resuming in providers {
            let outcome = with_wait(resuming(), None)
                .resume(&state)
                .unwrap()
                .run()
                .unwrap();
            assert_eq!(
                outcome.json().unwrap(),
                json!([
                    { "n": 42, "list": [1, "two"] },
                    0,
                    formatted(saving, BEFORE),
                    formatted(resuming, AFTER)
                ])
            );
        }
    }
}
