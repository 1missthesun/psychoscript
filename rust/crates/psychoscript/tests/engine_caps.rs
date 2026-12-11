//! The engine's caps on live objects, live strings and array length: today's values by default, each set by the
//! embedder through `Limits`, and each one's error naming the limit, its value and what the run held. The byte limit
//! (`max_heap_bytes`) bounds what they hold, independently.

#![cfg(feature = "compiler")]

use psychoscript::{
    DEFAULT_MAX_ARRAY_LENGTH, DEFAULT_MAX_OBJECTS, DEFAULT_MAX_STRINGS, Diagnostic, DiagnosticKind,
    HostFunction, HostValue, LIMIT_CEILING, Limits, Outcome, ProgramOptions, Runtime, from_bytes,
    to_bytes,
};
use serde_json::json;

fn failed(o: &Outcome) -> &Diagnostic {
    match &o.result {
        Ok(v) => panic!("expected a failure, got {v:?}"),
        Err(e) => e,
    }
}

/// Keeps `n` three-element arrays live: `n` objects besides the one holding them.
fn keep_arrays(n: usize) -> String {
    format!(
        "const keep = []; for (let i = 0; i < {n}; i++) keep.push([i, i + 1, i + 2]); return keep.length;"
    )
}

/// Keeps `n` distinct strings live.
fn keep_strings(n: usize) -> String {
    format!(
        "const keep = []; for (let i = 0; i < {n}; i++) keep.push('s' + i); return keep.length;"
    )
}

#[test]
fn the_defaults_are_todays_values() {
    assert_eq!(DEFAULT_MAX_OBJECTS, 2_000_000);
    assert_eq!(DEFAULT_MAX_STRINGS, 4_000_000);
    assert_eq!(DEFAULT_MAX_ARRAY_LENGTH, 10_000_000);
    assert_eq!(LIMIT_CEILING, u32::MAX as usize - 65_536);
}

#[test]
fn by_default_a_run_holds_up_to_two_million_objects() {
    let rt = Runtime::make();
    assert_eq!(
        rt.execute(&keep_arrays(1_990_000)).json().unwrap(),
        json!(1_990_000)
    );
    let out = rt.execute(&keep_arrays(2_100_000));
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::ObjectLimitExceeded);
    let message = e.message_lossy();
    assert!(
        message.starts_with(
            "Execution reached its live object limit of 2000000 (2000000 live objects)"
        ) && message.ends_with("raise Limits::max_objects."),
        "{message}"
    );
}

#[test]
fn a_raised_object_limit_admits_more() {
    let rt = Runtime::make().limits(Limits {
        max_objects: Some(3_500_000),
        ..Limits::default()
    });
    assert_eq!(
        rt.execute(&keep_arrays(3_000_000)).json().unwrap(),
        json!(3_000_000)
    );
}

#[test]
fn a_lowered_object_limit_names_its_value() {
    let rt = Runtime::make().limits(Limits {
        max_objects: Some(60_000),
        ..Limits::default()
    });
    let out = rt.execute(&keep_arrays(100_000));
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::ObjectLimitExceeded);
    assert!(
        e.message_lossy()
            .starts_with("Execution reached its live object limit of 60000 (60000 live objects)"),
        "{}",
        e.message_lossy()
    );
}

#[test]
fn by_default_a_run_holds_up_to_four_million_strings() {
    let rt = Runtime::make();
    let out = rt.execute(&keep_strings(4_100_000));
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::StringLimitExceeded);
    let message = e.message_lossy();
    assert!(
        message.starts_with("Execution reached its live string limit of 4000000 (")
            && message.ends_with(" live strings); raise Limits::max_strings."),
        "{message}"
    );
}

#[test]
fn a_raised_string_limit_admits_more() {
    let rt = Runtime::make().limits(Limits {
        max_strings: Some(6_000_000),
        ..Limits::default()
    });
    assert_eq!(
        rt.execute(&keep_strings(4_500_000)).json().unwrap(),
        json!(4_500_000)
    );
}

#[test]
fn by_default_arrays_and_buffers_stop_at_ten_million_elements() {
    let rt = Runtime::make();
    let out = rt.execute(
        "const tries = [() => new Float64Array(16_000_000), () => new ArrayBuffer(80_000_001), () => { const a = []; for (let i = 0; i < 10_000_001; i++) a.push(0); }];\n\
         return [new Float64Array(10_000_000).length, ...tries.map(f => { try { f(); return null; } catch (e) { return [e.name, e.message]; } })];",
    );
    assert_eq!(
        out.json().unwrap(),
        json!([
            10_000_000,
            ["RangeError", "Invalid array length"],
            ["RangeError", "Invalid array buffer length"],
            ["RangeError", "Invalid array length."]
        ])
    );
}

#[test]
fn a_raised_array_length_admits_longer_arrays_and_buffers() {
    let rt = Runtime::make().limits(Limits {
        max_array_length: Some(20_000_000),
        ..Limits::default()
    });
    let out = rt.execute(
        "const f = new Float64Array(16_000_000); f[15_999_999] = 2;\n\
         const a = []; for (let i = 0; i < 12_000_000; i++) a.push(i);\n\
         return [f.length, f[15_999_999], a.length, new ArrayBuffer(160_000_000).byteLength];",
    );
    assert_eq!(
        out.json().unwrap(),
        json!([16_000_000, 2, 12_000_000, 160_000_000])
    );
}

#[test]
fn the_byte_limit_still_bounds_what_raised_caps_admit() {
    let rt = Runtime::make().limits(Limits {
        max_objects: Some(10_000_000),
        max_heap_bytes: Some(64 << 20),
        ..Limits::default()
    });
    let out = rt.execute(&keep_arrays(3_000_000));
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::MemoryLimitExceeded);
    assert!(
        e.message_lossy().contains("of 67108864 bytes"),
        "{}",
        e.message_lossy()
    );
}

#[test]
fn caps_out_of_range_are_refused() {
    let mut cases = vec![
        Limits {
            max_objects: Some(0),
            ..Limits::default()
        },
        Limits {
            max_array_length: Some(0),
            ..Limits::default()
        },
    ];
    if let Some(over) = LIMIT_CEILING.checked_add(1) {
        cases.push(Limits {
            max_strings: Some(over),
            ..Limits::default()
        });
    }
    let expected = format!("must be from 1 to {LIMIT_CEILING}");
    for limits in cases {
        let refused = std::panic::catch_unwind(|| drop(Runtime::make().limits(limits)));
        let message = refused.expect_err("an out-of-range cap is refused");
        let text = message
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| message.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        assert!(text.contains(&expected), "{text}");
    }
}

#[test]
fn forged_snapshot_caps_are_refused() {
    let rt = Runtime::make();
    let (session, start) = rt.session("return {};", &ProgramOptions::default());
    start.result.expect("session start");
    let raw = to_bytes(&session.save().expect("save"));
    let base: serde_json::Value = serde_json::from_slice(&raw).expect("valid snapshot json");

    let over = LIMIT_CEILING as u64 + 1;
    let bad_values = [
        json!(0),
        json!(over),
        json!(-1),
        json!(1.5),
        json!("foo"),
        json!(true),
        json!(null),
    ];
    for key in ["maxObjects", "maxStrings", "maxArrayLength"] {
        for bad in &bad_values {
            let mut forged = base.clone();
            forged["header"]["limits"][key] = bad.clone();
            let bytes = serde_json::to_vec(&forged).expect("serialize forged");
            let snap = from_bytes(&bytes).expect("json decodes");
            let err = rt
                .restore_session(&snap)
                .err()
                .unwrap_or_else(|| panic!("{key} = {bad} must be refused"));
            assert!(
                err.message.contains("Invalid snapshot:"),
                "{key} = {bad}: {}",
                err.message
            );
        }
    }

    // Valid caps survive snapshot round-trip and remain enforced after restore.
    let capped = Runtime::make().limits(Limits {
        max_objects: Some(60_000),
        max_strings: Some(80_000),
        max_array_length: Some(5),
        ..Limits::default()
    });
    let (capped_session, capped_start) = capped.session(
        "const a = [1, 2, 3, 4, 5]; return { push6() { try { a.push(6); return 'ok'; } catch (e) { return e.name; } } };",
        &ProgramOptions::default(),
    );
    capped_start.result.expect("capped session start");
    let saved = capped_session.save().expect("save capped");
    let snap = from_bytes(&to_bytes(&saved)).expect("roundtrip");
    let mut restored = Runtime::make()
        .restore_session(&snap)
        .expect("valid caps restore");
    let out = restored.call("push6", &[]);
    assert_eq!(out.json().unwrap(), json!("RangeError"));
}

#[test]
fn host_array_crossing_honors_max_array_length() {
    let make_rt = |cap: usize| {
        Runtime::make()
            .limits(Limits {
                max_array_length: Some(cap),
                ..Limits::default()
            })
            .globals(|_| {
                [(
                    "makeArr",
                    HostFunction::new(|args, _| {
                        let n = args.first().and_then(HostValue::as_f64).unwrap_or(0.0) as usize;
                        HostValue::Array(vec![None; n])
                    }),
                )]
            })
    };

    // Lowered cap: 5 crosses, 6 fails with RangeError naming the configured cap.
    let low = make_rt(5);
    assert_eq!(
        low.execute(
            "const ok = makeArr(5).length;\n\
             let err = null;\n\
             try { makeArr(6); } catch (e) { err = [e.name, e.message]; }\n\
             return [ok, err];"
        )
        .json()
        .unwrap(),
        json!([
            5,
            [
                "RangeError",
                "makeArr produced an array of 6 items; at most 5 can cross."
            ]
        ])
    );

    // Raised cap: past the default 10_000_000 crosses, past the raised cap fails.
    let high = make_rt(10_000_005);
    assert_eq!(
        high.execute(
            "const ok = makeArr(10_000_002).length;\n\
             let err = null;\n\
             try { makeArr(10_000_006); } catch (e) { err = [e.name, e.message]; }\n\
             return [ok, err];"
        )
        .json()
        .unwrap(),
        json!([
            10_000_002,
            [
                "RangeError",
                "makeArr produced an array of 10000006 items; at most 10000005 can cross."
            ]
        ])
    );
}

#[test]
fn all_array_growth_and_split_paths_honor_max_array_length() {
    let rt = Runtime::make().limits(Limits {
        max_array_length: Some(5),
        ..Limits::default()
    });
    let out = rt.execute(
        r#"
        const check = (fn) => {
            try { fn(); return "ok"; } catch (e) { return [e.name, e.message]; }
        };
        const results = {
            unshift_ok: (() => { const a = [1, 2, 3]; return a.unshift(4, 5); })(),
            unshift_over: check(() => { const a = [1, 2, 3]; a.unshift(4, 5, 6); }),
            splice_ok: (() => { const a = [1, 2, 3, 4]; a.splice(1, 1, 8, 9); return a.length; })(),
            splice_over: check(() => { const a = [1, 2, 3, 4]; a.splice(1, 1, 7, 8, 9); }),
            toSpliced_ok: [1, 2, 3, 4].toSpliced(1, 1, 8, 9).length,
            toSpliced_over: check(() => [1, 2, 3, 4].toSpliced(1, 1, 7, 8, 9)),
            flat_ok: [[1, 2], [3, 4, 5]].flat().length,
            flat_over: check(() => [[1, 2, 3], [4, 5, 6]].flat()),
            flatMap_ok: [1, 2].flatMap(x => [x, x + 1]).length,
            flatMap_over: check(() => [1, 2, 3].flatMap(x => [x, x + 1])),
            spread_ok: [...[1, 2, 3], ...[4, 5]].length,
            spread_over: check(() => [...[1, 2, 3], ...[4, 5, 6]]),
            arrayPush_over: check(() => [...[1, 2, 3, 4, 5], 6]),
            split_single_ok: "a,b,c,d,e".split(",").length,
            split_single_limit_ok: "a,b,c,d,e,f".split(",", 5).length,
            split_single_over: check(() => "a,b,c,d,e,f".split(",")),
            split_multi_ok: "a--b--c--d--e".split("--").length,
            split_multi_over: check(() => "a--b--c--d--e--f".split("--")),
            split_empty_ok: "abcde".split("").length,
            split_empty_over: check(() => "abcdef".split("")),
            split_wtf_ok: "\ud800,\ud800,\ud800,\ud800,\ud800".split(",").length,
            split_wtf_over: check(() => "\ud800,\ud800,\ud800,\ud800,\ud800,\ud800".split(",")),
        };
        return results;
        "#,
    );
    let err = json!(["RangeError", "Invalid array length"]);
    assert_eq!(
        out.json().unwrap(),
        json!({
            "unshift_ok": 5,
            "unshift_over": err,
            "splice_ok": 5,
            "splice_over": err,
            "toSpliced_ok": 5,
            "toSpliced_over": err,
            "flat_ok": 5,
            "flat_over": err,
            "flatMap_ok": 4,
            "flatMap_over": err,
            "spread_ok": 5,
            "spread_over": err,
            "arrayPush_over": err,
            "split_single_ok": 5,
            "split_single_limit_ok": 5,
            "split_single_over": err,
            "split_multi_ok": 5,
            "split_multi_over": err,
            "split_empty_ok": 5,
            "split_empty_over": err,
            "split_wtf_ok": 5,
            "split_wtf_over": err,
        })
    );
}

#[test]
fn json_parse_honors_max_array_length() {
    let rt = Runtime::make().limits(Limits {
        max_array_length: Some(5),
        ..Limits::default()
    });
    let out = rt.execute(
        r#"
        const check = (fn) => {
            try { fn(); return "ok"; } catch (e) { return [e.name, e.message]; }
        };
        return {
            fast_ok: JSON.parse("[1,2,3,4,5]").length,
            fast_over: check(() => JSON.parse("[1,2,3,4,5,6]")),
            nested_over: check(() => JSON.parse('{"a":[1,2,3,4,5,6]}')),
            reviver_ok: JSON.parse("[1,2,3,4,5]", (_k, v) => v).length,
            reviver_over: check(() => JSON.parse("[1,2,3,4,5,6]", (_k, v) => v)),
            trailing_comma: check(() => JSON.parse("[1,2,3,4,5,]"))[0],
        };
        "#,
    );
    let err = json!(["RangeError", "Invalid array length"]);
    assert_eq!(
        out.json().unwrap(),
        json!({
            "fast_ok": 5,
            "fast_over": err,
            "nested_over": err,
            "reviver_ok": 5,
            "reviver_over": err,
            "trailing_comma": "SyntaxError",
        })
    );

    let one = Runtime::make().limits(Limits {
        max_array_length: Some(1),
        ..Limits::default()
    });
    let out = one.execute(
        r#"
        const check = (fn) => {
            try { fn(); return "ok"; } catch (e) { return [e.name, e.message]; }
        };
        return {
            empty: JSON.parse("[]").length,
            one: JSON.parse("[1]").length,
            two: check(() => JSON.parse("[1,2]")),
            two_reviver: check(() => JSON.parse("[1,2]", (_k, v) => v)),
            trailing: check(() => JSON.parse("[1,]"))[0],
        };
        "#,
    );
    assert_eq!(
        out.json().unwrap(),
        json!({
            "empty": 0,
            "one": 1,
            "two": err,
            "two_reviver": err,
            "trailing": "SyntaxError",
        })
    );
}

#[test]
fn huge_array_allocation_with_raised_cap_fails_with_memory_limit_not_oom() {
    let rt = Runtime::make().limits(Limits {
        max_array_length: Some(1_500_000_000),
        max_heap_bytes: Some(64 << 20),
        ..Limits::default()
    });
    for code in [
        "new Array(1_000_000_000); return 1;",
        "const a = []; a.length = 1_000_000_000; return a.length;",
        "const a = []; a[1_600_000_000] = 1; a.length = 1_000_000_000; return a.length;",
    ] {
        let out = rt.execute(code);
        let e = failed(&out);
        assert_eq!(
            e.kind,
            DiagnosticKind::MemoryLimitExceeded,
            "{code}: {}",
            e.message_lossy()
        );
    }
}
