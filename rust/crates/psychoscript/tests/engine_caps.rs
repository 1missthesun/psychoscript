//! The engine's caps on live objects, live strings and array length: today's values by default, each set by the
//! embedder through `Limits`, and each one's error naming the limit, its value and what the run held. The byte limit
//! (`max_heap_bytes`) bounds what they hold, independently.

#![cfg(feature = "compiler")]

use psychoscript::{
    DEFAULT_MAX_ARRAY_LENGTH, DEFAULT_MAX_OBJECTS, DEFAULT_MAX_STRINGS, Diagnostic, DiagnosticKind,
    HostFunction, HostValue, LIMIT_CEILING, LimitNames, Limits, OBJECT_BYTES, Outcome,
    ProgramOptions, Runtime, STRING_BYTES, from_bytes, to_bytes,
};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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

/// The program `keep_arrays` and `keep_strings` run, on two lines so its stop has a line to be located at.
const GROW_OBJECTS: &str =
    "const keep = [];\nfor (let i = 0; i < 100000; i++) keep.push([i]);\nreturn keep.length;";
const GROW_STRINGS: &str =
    "const keep = [];\nfor (let i = 0; i < 100000; i++) keep.push('s' + i);\nreturn keep.length;";

fn named() -> LimitNames {
    LimitNames {
        max_objects: Some("max_objects"),
        max_strings: Some("max_strings"),
        max_heap_bytes: Some("max_heap_mb"),
        ..LimitNames::default()
    }
}

#[test]
fn a_limit_stop_names_the_embedders_setting() {
    let caps = Limits {
        max_objects: Some(60_000),
        max_strings: Some(60_000),
        ..Limits::default()
    };
    let cases = [
        (
            GROW_OBJECTS,
            caps,
            "; raise max_objects.",
            "; raise Limits::max_objects.",
        ),
        (
            GROW_STRINGS,
            caps,
            "; raise max_strings.",
            "; raise Limits::max_strings.",
        ),
        (
            GROW_OBJECTS,
            Limits {
                max_heap_bytes: Some(1 << 20),
                ..Limits::default()
            },
            "of 1048576 bytes; raise max_heap_mb.",
            "of 1048576 bytes.",
        ),
    ];
    for (code, limits, with_names, by_default) in cases {
        let out = Runtime::make()
            .limits(Limits {
                names: named(),
                ..limits
            })
            .execute(code);
        let message = failed(&out).message_lossy();
        assert!(message.ends_with(with_names), "{message}");
        let out = Runtime::make().limits(limits).execute(code);
        let message = failed(&out).message_lossy();
        assert!(message.ends_with(by_default), "{message}");
    }
}

#[test]
fn an_object_or_string_limit_stop_is_located_at_its_program_line() {
    let cases = [
        (
            GROW_OBJECTS,
            Limits {
                max_objects: Some(60_000),
                ..Limits::default()
            },
            DiagnosticKind::ObjectLimitExceeded,
        ),
        (
            GROW_STRINGS,
            Limits {
                max_strings: Some(60_000),
                ..Limits::default()
            },
            DiagnosticKind::StringLimitExceeded,
        ),
    ];
    for (code, limits, kind) in cases {
        let out = Runtime::make().limits(limits).execute(code);
        let e = failed(&out);
        assert_eq!(e.kind, kind);
        let (line, column) = e
            .location
            .unwrap_or_else(|| panic!("{kind:?} has no location"));
        assert_eq!(line, 2, "{kind:?} at {line}:{column}");
        assert!(column > 1, "{kind:?} at {line}:{column}");
    }
    // The memory limit stop is unlocated, as the reference's is.
    let out = Runtime::make()
        .limits(Limits {
            max_heap_bytes: Some(1 << 20),
            ..Limits::default()
        })
        .execute(GROW_OBJECTS);
    assert_eq!(failed(&out).kind, DiagnosticKind::MemoryLimitExceeded);
    assert_eq!(failed(&out).location, None);
}

#[test]
fn limit_names_are_the_resuming_runtimes_and_never_saved() {
    let limits = Limits {
        max_objects: Some(60_000),
        ..Limits::default()
    };
    let saving = Runtime::make().limits(Limits {
        names: LimitNames {
            max_objects: Some("saved_name"),
            ..LimitNames::default()
        },
        ..limits
    });
    let (session, start) = saving.session(
        "return { grow() { const keep = []; for (let i = 0; i < 100000; i++) keep.push([i]); return keep.length; } };",
        &ProgramOptions::default(),
    );
    start.result.expect("session start");
    let bytes = to_bytes(&session.save().expect("save"));
    assert!(
        !String::from_utf8_lossy(&bytes).contains("saved_name"),
        "a snapshot holds no setting names"
    );
    let resuming = Runtime::make().limits(Limits {
        names: LimitNames {
            max_objects: Some("resumed_name"),
            ..LimitNames::default()
        },
        ..Limits::default()
    });
    let mut restored = resuming
        .restore_session(&from_bytes(&bytes).expect("decodes"))
        .expect("restores");
    let out = restored.call("grow", &[]);
    let message = failed(&out).message_lossy();
    assert!(message.ends_with("; raise resumed_name."), "{message}");
    assert!(message.contains("live object limit of 60000"), "{message}");
}

#[test]
fn the_per_item_sizes_bound_what_a_byte_budget_holds() {
    assert_eq!((OBJECT_BYTES, STRING_BYTES), (64, 16));
    // Caps derived from the budget never stop a run before the budget does.
    let budget: u64 = 8 << 20;
    for code in [GROW_OBJECTS, GROW_STRINGS] {
        let out = Runtime::make()
            .limits(Limits {
                max_heap_bytes: Some(budget),
                max_objects: Some((budget / OBJECT_BYTES) as usize),
                max_strings: Some((budget / STRING_BYTES) as usize),
                ..Limits::default()
            })
            .execute(&code.replace("100000", "1000000"));
        assert_eq!(failed(&out).kind, DiagnosticKind::MemoryLimitExceeded);
    }
}

#[test]
fn inline_allocating_ops_report_exact_limit_location() {
    let obj_cap = Limits {
        max_objects: Some(60_000),
        ..Limits::default()
    };
    let str_cap = Limits {
        max_strings: Some(60_000),
        ..Limits::default()
    };
    let cases = [
        (
            "const keep = [];\nfor (let i = 0; i < 100000; i++) {\n  keep[i] = [i];\n}",
            obj_cap,
            DiagnosticKind::ObjectLimitExceeded,
            3u32,
        ),
        (
            "Math.abs(1);\nconst keep = [];\nfor (let i = 0; i < 100000; i++) {\n  keep[i] = { i };\n}",
            obj_cap,
            DiagnosticKind::ObjectLimitExceeded,
            4u32,
        ),
        (
            "const keep = [];\nfor (let i = 0; i < 100000; i++) {\n  const x = [i];\n  keep.push(x);\n}",
            obj_cap,
            DiagnosticKind::ObjectLimitExceeded,
            3u32,
        ),
        (
            "const keep = [];\nfor (let i = 0; i < 100000; i++) {\n  keep[i] = `s${i}`;\n}",
            str_cap,
            DiagnosticKind::StringLimitExceeded,
            3u32,
        ),
        (
            "const src = '[' + '{}'.repeat(0) + Array.from({ length: 70000 }, () => '{}').join(',') + ']';\nMath.abs(1);\nconst parsed = JSON.parse(src);\nconst after = {};\nreturn [parsed.length, after];",
            obj_cap,
            DiagnosticKind::ObjectLimitExceeded,
            3u32,
        ),
    ];
    for (code, limits, kind, expected_line) in cases {
        let out = Runtime::make().limits(limits).execute(code);
        let e = failed(&out);
        assert_eq!(e.kind, kind, "code:\n{code}");
        let (line, column) = e
            .location
            .unwrap_or_else(|| panic!("{kind:?} has no location for:\n{code}"));
        assert_eq!(
            line, expected_line,
            "{kind:?} at {line}:{column}, expected line {expected_line} for:\n{code}"
        );
        assert!(column >= 1, "{kind:?} at {line}:{column}");
    }
}

#[test]
fn arguments_rest_and_for_in_report_exact_limit_location() {
    let obj_cap = Limits {
        max_objects: Some(60_000),
        ..Limits::default()
    };
    // Each recursive call holds one ListIter in its for...in slot until the object limit trips, below MAX_DEPTH.
    let for_in_cap = Limits {
        max_objects: Some(9_000),
        ..Limits::default()
    };
    let str_cap = Limits {
        max_strings: Some(60_000),
        ..Limits::default()
    };
    let cases = [
        (
            "Math.abs(1);\nfunction f() { return arguments; }\nconst keep = [];\nfor (let i = 0; i < 100000; i++) keep[i] = f();",
            obj_cap,
            DiagnosticKind::ObjectLimitExceeded,
            2u32,
            1u32,
        ),
        (
            "Math.abs(1);\nfunction f(...rest) { return rest; }\nconst keep = [];\nfor (let i = 0; i < 100000; i++) keep[i] = f(1);",
            obj_cap,
            DiagnosticKind::ObjectLimitExceeded,
            2u32,
            12u32,
        ),
        (
            "Math.abs(1);\nconst o = { a: 1 };\nfunction f() {\n  for (const k in o) {\n    f();\n  }\n}\nf();",
            for_in_cap,
            DiagnosticKind::ObjectLimitExceeded,
            4u32,
            19u32,
        ),
        (
            "Math.abs(1);\nconst s = 'x'.repeat(100000);\nconst keep = [];\nfor (let i = 0; i < 200; i++) {\n  for (const k in s) keep.push(k);\n}",
            str_cap,
            DiagnosticKind::StringLimitExceeded,
            5u32,
            19u32,
        ),
    ];
    let mut failures = Vec::new();
    for (code, limits, expected_kind, expected_line, expected_column) in cases {
        let out = Runtime::make().limits(limits).execute(code);
        let e = failed(&out);
        if e.kind != expected_kind {
            failures.push(format!(
                "expected {expected_kind:?}, got {:?} for:\n{code}",
                e.kind
            ));
            continue;
        }
        match e.location {
            Some((line, column)) if (line, column) == (expected_line, expected_column) => {}
            Some((line, column)) => failures.push(format!(
                "{expected_kind:?} at {line}:{column}, expected {expected_line}:{expected_column} for:\n{code}"
            )),
            None => failures.push(format!(
                "{expected_kind:?} has no location, expected {expected_line}:{expected_column} for:\n{code}"
            )),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn live_session_enter_and_enter_with_preserve_location_and_limit_names() {
    let rt = Runtime::make().limits(Limits {
        max_objects: Some(60_000),
        names: LimitNames {
            max_objects: Some("host_max_objects"),
            max_strings: Some("host_max_strings"),
            max_heap_bytes: Some("host_max_heap_bytes"),
            ..LimitNames::default()
        },
        ..Limits::default()
    });
    let mut session = rt
        .live_session(
            "return {\n  grow() {\n    const keep = [];\n    for (let i = 0; i < 100000; i++) {\n      keep[i] = [i];\n    }\n  }\n};",
            &ProgramOptions::new(),
        )
        .expect("live session should start");

    // Per-entry limits that leave `names` unset inherit the runtime's configured names,
    // and restore the session's previous limits afterwards.
    let ok = session
        .enter_with(
            &Limits {
                max_objects: Some(80_000),
                ..Limits::default()
            },
            |_ctx| 42,
        )
        .expect("enter_with within cap succeeds");
    assert_eq!(ok, 42);

    // Trigger ObjectLimitExceeded inside enter_with without repeating `names`.
    let err = session
        .enter_with(
            &Limits {
                max_objects: Some(60_000),
                ..Limits::default()
            },
            |ctx| {
                let api = ctx.eval_module(
                    "return {\n  boom() {\n    const keep = [];\n    for (let i = 0; i < 100000; i++) {\n      keep[i] = [i];\n    }\n  }\n};",
                    "grow.js",
                );
                if let Ok(obj) = api
                    && let Ok(boom) = ctx.get(obj, "boom")
                {
                    let _ = ctx.call(boom, obj, &[]);
                }
            },
        )
        .expect_err("enter_with should fail with ObjectLimitExceeded");
    assert_eq!(err.kind, DiagnosticKind::ObjectLimitExceeded);
    assert!(
        err.message_lossy().ends_with("; raise host_max_objects."),
        "inherited name missing: {}",
        err.message_lossy()
    );
    let (line, _) = err
        .location
        .expect("enter_with fatal should carry location");
    assert_eq!(
        line, 5,
        "expected line 5 in grow.js, got {:?}",
        err.location
    );

    // Sticky fatal returns on subsequent `enter` and `enter_with` preserve location too.
    let sticky_enter = session.enter(|_| ()).expect_err("sticky fatal on enter");
    assert_eq!(sticky_enter.kind, DiagnosticKind::ObjectLimitExceeded);
    assert_eq!(sticky_enter.location, err.location);

    let sticky_enter_with = session
        .enter_with(&Limits::default(), |_| ())
        .expect_err("sticky fatal on enter_with");
    assert_eq!(sticky_enter_with.kind, DiagnosticKind::ObjectLimitExceeded);
    assert_eq!(sticky_enter_with.location, err.location);

    // Also verify plain `LiveSession::enter` directly preserves location and setting names.
    let mut session2 = rt
        .live_session("return { ok: true };", &ProgramOptions::new())
        .expect("live session2 should start");
    let err2 = session2
        .enter(|ctx| {
            let obj = ctx
                .eval_module(
                    "const keep = [];\nfor (let i = 0; i < 100000; i++) {\n  keep[i] = { i };\n}\nreturn keep.length;",
                    "direct.js",
                );
            let _ = obj;
        })
        .expect_err("enter should fail with ObjectLimitExceeded");
    assert_eq!(err2.kind, DiagnosticKind::ObjectLimitExceeded);
    assert!(
        err2.message_lossy().ends_with("; raise host_max_objects."),
        "{}",
        err2.message_lossy()
    );
    let (line2, _) = err2.location.expect("enter fatal should carry location");
    assert_eq!(
        line2, 3,
        "expected line 3 in direct.js, got {:?}",
        err2.location
    );
}

/// Programs whose numeric and BigInt property keys are made by `Vm::key_of`, each assignment on line 4 column 3.
const NUMERIC_KEYS: &str = "const o = {};\nMath.abs(1);\nfor (let i = 0; i < 100000; i++) {\n  o[i] = 1;\n}\nreturn Object.keys(o).length;";
const BIGINT_KEYS: &str = "const o = {};\nMath.abs(1);\nfor (let i = 0n; i < 100000n; i++) {\n  o[i] = 1;\n}\nreturn Object.keys(o).length;";

#[test]
fn numeric_and_bigint_keys_honor_max_strings_with_exact_location() {
    let limits = Limits {
        max_strings: Some(60_000),
        ..Limits::default()
    };
    for code in [NUMERIC_KEYS, BIGINT_KEYS] {
        let out = Runtime::make().limits(limits).execute(code);
        let e = failed(&out);
        assert_eq!(e.kind, DiagnosticKind::StringLimitExceeded, "{code}");
        assert_eq!(
            e.location,
            Some((4, 3)),
            "{code}: {} {}",
            e.kind,
            e.message_lossy()
        );
    }
}

#[test]
fn repeated_numeric_keys_do_not_raise_the_string_or_heap_limit() {
    let rt = Runtime::make().limits(Limits {
        max_strings: Some(60_000),
        max_heap_bytes: Some(64 << 10),
        ..Limits::default()
    });
    let out = rt.execute(
        "const o = {};\nfor (let i = 0; i < 100000; i++) o[i % 100] = i;\nreturn Object.keys(o).length;",
    );
    assert_eq!(out.json().unwrap(), json!(100));
}

#[test]
fn regexp_exec_and_test_subject_strings_honor_max_strings() {
    let rt = Runtime::make().limits(Limits {
        max_strings: Some(60_000),
        ..Limits::default()
    });
    for code in [
        "const s = 'abc';\nlet n = 0;\nfor (let i = 0; i < 100000; i++) {\n  if (/z/.test(s) === false) n++;\n}\nreturn n;",
        "const s = 'abc';\nlet n = 0;\nfor (let i = 0; i < 100000; i++) {\n  if (/z/.exec(s) === null) n++;\n}\nreturn n;",
    ] {
        let out = rt.execute(code);
        assert_eq!(out.json().unwrap(), json!(100000), "{code}");
    }
    // A match's input keeps the converted subject live, so these still raise the string limit.
    for code in [
        "const keep = [];\nfor (let i = 0; i < 100000; i++) keep.push(/./.exec(i));\nreturn keep.length;",
        "const keep = [];\nfor (let i = 0; i < 100000; i++) keep.push(/./.exec({ toString() { return 'k' + i; } }));\nreturn keep.length;",
    ] {
        let out = rt.execute(code);
        let e = failed(&out);
        assert_eq!(e.kind, DiagnosticKind::StringLimitExceeded, "{code}");
        assert!(
            e.location.is_some(),
            "{code}: StringLimitExceeded has no location"
        );
    }
}

#[test]
fn object_keys_failure_stops_at_its_site_without_a_partial_list() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let rt = Runtime::make()
        .limits(Limits {
            max_strings: Some(60_000),
            ..Limits::default()
        })
        .globals(move |_| {
            let seen = seen.clone();
            [(
                "sink",
                HostFunction::new(move |_, _| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    HostValue::Undefined
                }),
            )]
        });
    let code = "const a = new Array(100000).fill(1);\nMath.abs(1);\n\nsink(Object.keys(a).length);\nconst keep = [];\nfor (let i = 0; i < 100000; i++) keep.push('t' + i);\nreturn keep.length;";
    let out = rt.execute(code);
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::StringLimitExceeded, "{code}");
    assert_eq!(e.location, Some((4, 6)), "{code}: {}", e.message_lossy());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "sink received a partial list"
    );
}

/// A runtime whose host `sink` counts how often the program reaches it.
fn sink_runtime(limits: Limits) -> (Runtime, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let rt = Runtime::make().limits(limits).globals(move |_| {
        let seen = seen.clone();
        [(
            "sink",
            HostFunction::new(move |_, _| {
                seen.fetch_add(1, Ordering::SeqCst);
                HostValue::Undefined
            }),
        )]
    });
    (rt, calls)
}

#[test]
fn string_object_keys_entries_values_and_for_in_honor_max_strings() {
    let caps = Limits {
        max_strings: Some(60_000),
        ..Limits::default()
    };
    for code in [
        "const s = 'a'.repeat(100000);\nsink(Object.keys(s).length);",
        "const s = 'a'.repeat(100000);\nsink(Object.values(s).length);",
        "const s = 'a'.repeat(100000);\nsink(Object.entries(s).length);",
        "const s = 'a'.repeat(100000);\nfor (const k in s) { sink(k); break; }",
    ] {
        let (rt, calls) = sink_runtime(caps);
        let out = rt.execute(code);
        let e = failed(&out);
        assert_eq!(
            e.kind,
            DiagnosticKind::StringLimitExceeded,
            "{code}: {}",
            e.message_lossy()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "sink ran for: {code}");
    }
}

#[test]
fn string_building_builtins_honor_max_strings_before_returning() {
    let caps = Limits {
        max_strings: Some(60_000),
        ..Limits::default()
    };
    for code in [
        "const p = '[' + '\"a\",'.repeat(69999) + '\"a\"]';\nsink(JSON.parse(p).length);",
        "const p = '[' + '\"a\\\\n\",'.repeat(69999) + '\"a\\\\n\"]';\nsink(JSON.parse(p).length);",
        "const s = 'a,'.repeat(70000);\nsink(s.split(',').length);",
        "const s = 'a,'.repeat(70000);\nsink(s.split(/,/).length);",
        "const s = '\\u00e9'.repeat(70000);\nsink(s.split('').length);",
        "const s = 'a'.repeat(70000);\nsink(s.match(/./g).length);",
    ] {
        let (rt, calls) = sink_runtime(caps);
        let out = rt.execute(code);
        let e = failed(&out);
        assert_eq!(
            e.kind,
            DiagnosticKind::StringLimitExceeded,
            "{code}: {}",
            e.message_lossy()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "sink ran for: {code}");
    }
}

#[test]
fn string_spread_and_array_from_honor_max_strings_before_returning() {
    let caps = Limits {
        max_strings: Some(60_000),
        ..Limits::default()
    };
    for code in [
        "sink([...'\\u00e9'.repeat(70000)].length);",
        "sink(Array.from('\\u00e9'.repeat(70000)).length);",
    ] {
        let (rt, calls) = sink_runtime(caps);
        let out = rt.execute(code);
        let e = failed(&out);
        assert_eq!(
            e.kind,
            DiagnosticKind::StringLimitExceeded,
            "{code}: {}",
            e.message_lossy()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "sink ran for: {code}");
    }
}

#[test]
fn string_from_code_point_honors_max_strings_at_the_cap() {
    let caps = Limits {
        max_strings: Some(60_000),
        ..Limits::default()
    };
    let (probe, _) = sink_runtime(caps);
    let program = |n: usize| {
        format!(
            "const keep = []; for (let i = 0; i < {n}; i++) keep.push('k' + i);\nsink(String.fromCodePoint(0x1F600));"
        )
    };
    let fits = |n: usize| probe.execute(&program(n)).result.is_ok();
    let (mut lo, mut hi) = (0usize, 1usize);
    while fits(hi) {
        lo = hi;
        hi *= 2;
    }
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    // One more live string than fits leaves the string table at its cap when fromCodePoint runs.
    let code = program(lo + 1);
    let (rt, calls) = sink_runtime(caps);
    let out = rt.execute(&code);
    let e = failed(&out);
    assert_eq!(
        e.kind,
        DiagnosticKind::StringLimitExceeded,
        "{}",
        e.message_lossy()
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "sink ran at the string cap"
    );
}

#[test]
fn other_program_driven_key_generation_honors_max_strings() {
    let rt = Runtime::make().limits(Limits {
        max_strings: Some(60_000),
        ..Limits::default()
    });
    let cases = [
        "const a = new Array(100000).fill(1);\nreturn Object.keys(a).length;",
        "const a = new Array(100000).fill(1);\nreturn Object.getOwnPropertyNames(a).length;",
        "const a = [];\nfor (let i = 0; i < 100000; i++) a.push(String.fromCharCode(0x4e00, i));\nreturn a.length;",
    ];
    for code in cases {
        let out = rt.execute(code);
        let e = failed(&out);
        assert_eq!(
            e.kind,
            DiagnosticKind::StringLimitExceeded,
            "{}: {}",
            &code[..code.len().min(120)],
            e.message_lossy()
        );
    }
    let keys: String = (0..5_000)
        .map(|i| format!(r#""k{i}":1"#))
        .collect::<Vec<_>>()
        .join(",");
    let parsed = format!("const o = JSON.parse('{{{keys}}}');\nreturn Object.keys(o).length;");
    let out = Runtime::make()
        .limits(Limits {
            max_strings: Some(4_000),
            ..Limits::default()
        })
        .execute(&parsed);
    let e = failed(&out);
    assert_eq!(
        e.kind,
        DiagnosticKind::StringLimitExceeded,
        "{}: {}",
        &parsed[..parsed.len().min(120)],
        e.message_lossy()
    );
}

#[test]
fn empty_and_whitespace_limit_names_fall_back_to_unset() {
    for blank in [Some(""), Some("   "), Some("\t\n")] {
        let blank_names = LimitNames {
            max_objects: blank,
            max_strings: blank,
            max_heap_bytes: blank,
            max_result_bytes: blank,
        };
        let obj_out = Runtime::make()
            .limits(Limits {
                max_objects: Some(60_000),
                names: blank_names,
                ..Limits::default()
            })
            .execute(GROW_OBJECTS);
        let obj_msg = failed(&obj_out).message_lossy();
        assert!(
            obj_msg.ends_with("; raise Limits::max_objects."),
            "blank {blank:?} produced: {obj_msg}"
        );
        assert!(!obj_msg.contains("; raise ."), "{obj_msg}");

        let str_out = Runtime::make()
            .limits(Limits {
                max_strings: Some(60_000),
                names: blank_names,
                ..Limits::default()
            })
            .execute(GROW_STRINGS);
        let str_msg = failed(&str_out).message_lossy();
        assert!(
            str_msg.ends_with("; raise Limits::max_strings."),
            "blank {blank:?} produced: {str_msg}"
        );
        assert!(!str_msg.contains("; raise ."), "{str_msg}");

        let heap_out = Runtime::make()
            .limits(Limits {
                max_heap_bytes: Some(1 << 20),
                names: blank_names,
                ..Limits::default()
            })
            .execute(GROW_OBJECTS);
        let heap_msg = failed(&heap_out).message_lossy();
        assert!(
            heap_msg.ends_with("of 1048576 bytes."),
            "blank {blank:?} produced: {heap_msg}"
        );
        assert!(!heap_msg.contains("; raise"), "{heap_msg}");
    }
}
