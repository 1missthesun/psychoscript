//! Host-facing behavior the conformance cases do not cover: limits, diagnostics and the data boundary.

#![cfg(feature = "compiler")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use psychoscript::{
    Data, DiagnosticKind, HostFunction, HostString, HostValue, Json, Limits, ProgramOptions,
    RunOutcome, Runtime, Translate, TranslateFunctions, Val, from_bytes, to_bytes,
};
use serde_json::json;

fn run(rt: &Runtime, code: &str) -> psychoscript::Outcome {
    rt.execute(code)
}

/// A runtime whose `echo(value)` gives its argument back and keeps what it received; functions in arguments are
/// left out, as `JSON.stringify` does.
fn echo() -> (Runtime, Arc<Mutex<Vec<HostValue>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = seen.clone();
    let rt = Runtime::make()
        .translate(Translate {
            functions: TranslateFunctions::Drop,
            ..Translate::default()
        })
        .globals(move |_| {
            let kept = kept.clone();
            [(
                "echo",
                HostFunction::new(move |args, _| {
                    let v = args.into_iter().next().unwrap_or_default();
                    kept.lock().unwrap().push(v.clone());
                    v
                }),
            )]
        });
    (rt, seen)
}

#[test]
fn timeout_interrupts_busy_loops() {
    let rt = Runtime::make().limits(Limits {
        timeout_ms: Some(50),
        ..Limits::default()
    });
    let outcome = run(&rt, "try { while (true) {} } catch (e) { return 'caught' }");
    assert_eq!(
        outcome.result.unwrap_err().kind,
        DiagnosticKind::TimeoutExceeded
    );
}

// Thirty doublings make a text 2^30 times longer than the thirty arrays holding it (the reference's limits.test.ts).
#[test]
fn console_text_of_shared_values_is_refused_past_the_string_limit() {
    let rt = Runtime::make();
    let shared = "let a = [1]; for (let i = 0; i < 30; i++) a = [a, a];";
    let refused = |code: &str| {
        let outcome = run(
            &rt,
            &format!("{shared} try {{ {code} }} catch (e) {{ return e.name + ': ' + e.message }}"),
        );
        assert_eq!(
            outcome.result.unwrap().to_json(),
            json!("RangeError: Invalid string length"),
            "{code}"
        );
    };
    refused("console.log(a)");
    refused(
        "const rows = []; for (let i = 0; i < 5000; i++) rows.push({ ['k' + i]: i }); console.table(rows)",
    );
    refused(
        "const columns = Array.from({ length: 5000 }, (_, i) => 'k' + i); console.table(Array(5000).fill({}), columns)",
    );
    let thrown = run(&rt, &format!("{shared} throw a")).result.unwrap_err();
    assert_eq!(thrown.kind, DiagnosticKind::ExecutionFailure);
    assert_eq!(
        thrown.message.to_string_lossy(),
        "RangeError: Invalid string length"
    );
}

#[test]
fn output_limit_truncates_result_and_logs() {
    let rt = Runtime::make().limits(Limits {
        max_output_bytes: Some(40),
        ..Limits::default()
    });
    let outcome = run(
        &rt,
        "for (let i = 0; i < 10; i++) console.log('line ' + i); return 'x'.repeat(100)",
    );
    assert!(outcome.truncated);
    let value = outcome.result.unwrap();
    assert!(
        value
            .as_string()
            .and_then(|s| s.as_str())
            .unwrap()
            .contains("[result truncated: 102 bytes")
    );
    assert_eq!(
        outcome.logs,
        vec!["[logs truncated: showing 0 of 10 lines]"]
    );
}

#[test]
fn host_arguments_and_results_are_copies() {
    let (rt, seen) = echo();
    let outcome = run(
        &rt,
        "const o = { a: 1, f() {}, u: undefined, n: [NaN] }; const r = echo(o); r.a = 2; return [o.a, r, 'u' in r]",
    );
    assert_eq!(
        outcome.result.unwrap(),
        json!([1, { "a": 2, "n": [null] }, true])
    );
    let seen = seen.lock().unwrap()[0].clone();
    assert!(matches!(seen.get("u"), Some(HostValue::Undefined)));
    assert!(seen.get("f").is_none());
    assert!(
        matches!(seen.get("n"), Some(HostValue::Array(n)) if matches!(n[..], [Some(HostValue::Number(x))] if x.is_nan()))
    );
}

#[test]
fn marked_functions_cross_as_markers_and_leave_json() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = seen.clone();
    let rt = Runtime::make()
        .translate(Translate {
            functions: TranslateFunctions::Mark,
            ..Translate::default()
        })
        .globals(move |_| {
            let kept = kept.clone();
            [(
                "view",
                HostFunction::new(move |args, _| {
                    kept.lock().unwrap().extend(args);
                    HostValue::Undefined
                }),
            )]
        });
    let outcome = run(
        &rt,
        "view({ type: 'button', onPress() {}, children: [{ onPress: () => 1 }, 2] })",
    );
    assert!(outcome.result.is_ok());
    let seen = seen.lock().unwrap()[0].clone();
    assert!(matches!(
        seen.get("onPress"),
        Some(HostValue::FunctionMarker)
    ));
    assert!(
        matches!(seen.get("children"), Some(HostValue::Array(c)) if matches!(&c[0], Some(o) if matches!(o.get("onPress"), Some(HostValue::FunctionMarker))))
    );
    assert_eq!(
        seen.to_json().unwrap(),
        json!({ "type": "button", "children": [{}, 2] })
    );
    assert_eq!(
        HostValue::array([HostValue::FunctionMarker])
            .to_json()
            .unwrap(),
        json!([null])
    );
    // The result marks its functions too.
    let result = run(
        &rt,
        "return { type: 'button', onPress() {}, children: [() => 1, 2] }",
    )
    .result
    .unwrap();
    assert_eq!(
        result,
        Data::Object(vec![
            ("type".into(), Data::from("button")),
            ("onPress".into(), Data::FunctionMarker),
            (
                "children".into(),
                Data::Array(vec![Data::FunctionMarker, Data::from(json!(2))])
            ),
        ])
    );
    assert_eq!(
        result.to_json(),
        json!({ "type": "button", "children": [null, 2] })
    );
    assert_eq!(
        result.to_json_string(),
        r#"{"type":"button","children":[null,2]}"#
    );
    assert_eq!(
        run(&rt, "return () => 1").result.unwrap(),
        Data::FunctionMarker
    );
}

#[test]
fn syntax_errors_name_the_token_and_show_the_source() {
    let rt = Runtime::make();
    let reason = |code: &str| {
        let d = run(&rt, code).result.unwrap_err();
        let message = d.message_lossy();
        message.split(". Code must").next().unwrap().to_owned()
    };
    let reasons: Vec<String> = [
        "return 1 +",
        "x = 1 'a'",
        "const `a`",
        "x = 1 2",
        "x = 1 .5",
        "x = 1 if",
        "x = 1 été",
        "f(>>>= 1)",
        "a ) b",
    ]
    .into_iter()
    .map(reason)
    .collect();
    assert_eq!(
        reasons,
        [
            "SyntaxError: Unexpected end of input",
            "SyntaxError: Unexpected string",
            "SyntaxError: Unexpected template string",
            "SyntaxError: Unexpected number",
            "SyntaxError: Unexpected number",
            "SyntaxError: Unexpected token 'if'",
            "SyntaxError: Unexpected identifier 'été'",
            "SyntaxError: Unexpected token '>>>='",
            "SyntaxError: Unexpected token ')'",
        ]
    );
    let d = run(&rt, "const a = 1\nconst b = 2\nreturn a +* b")
        .result
        .unwrap_err();
    assert_eq!(
        d.message,
        "SyntaxError: Unexpected token '*'. Code must be plain JavaScript written as a program body.\n    at <program>:3:11\n\n  2 | const b = 2\n> 3 | return a +* b\n    |           ^"
    );
    // A long line shows the 120 UTF-16 units around the error, and the line before only when they start at its start.
    let long = format!("const a = 1\n\t{} ) {}", "x".repeat(200), "y".repeat(200));
    let d = run(&rt, &long).result.unwrap_err();
    let message = d.message_lossy();
    let frame: Vec<&str> = message.split('\n').skip(3).collect();
    let line = format!("> 2 | …{} ) {}…", "x".repeat(59), "y".repeat(58));
    let caret = format!("    | {}^", " ".repeat(61));
    assert_eq!(frame, [line.as_str(), caret.as_str()]);
    let start = format!("const a = 1\n\tfoo bar{}", "z".repeat(200));
    let d = run(&rt, &start).result.unwrap_err();
    let message = d.message_lossy();
    let frame: Vec<&str> = message.split('\n').skip(3).collect();
    let line = format!("> 2 | \tfoo bar{}…", "z".repeat(112));
    assert_eq!(frame, ["  1 | const a = 1", line.as_str(), "    | \t    ^"]);
}

#[test]
fn unsupported_syntax_has_a_location() {
    let d = run(
        &Runtime::make(),
        "const a = 1\nconst B = class { static {} }",
    )
    .result
    .unwrap_err();
    assert_eq!(d.kind, DiagnosticKind::UnsupportedSyntax);
    assert_eq!(d.location, Some((2, 19)));
    // As the reference reports it, with the orientation it also suggests (the streaming recording checks the
    // message, not the suggestions).
    assert_eq!(d.suggestions.len(), 1);
    assert_eq!(
        d.message,
        "SyntaxError: Class static blocks are not supported. Assign static fields instead.\n    at <program>:2:19"
    );
    // Rethrown, it keeps them.
    let again = run(
        &Runtime::make(),
        "let e; try { class A { static {} } } catch (x) { e = x }\nthrow e",
    )
    .result
    .unwrap_err();
    assert_eq!(again.kind, DiagnosticKind::UnsupportedSyntax);
    assert_eq!(again.location, Some((1, 24)));
    assert_eq!(again.suggestions, d.suggestions);
}

#[test]
fn runtime_errors_report_their_location() {
    let d = run(&Runtime::make(), "const x = null\nreturn x.y")
        .result
        .unwrap_err();
    assert_eq!(d.kind, DiagnosticKind::ExecutionFailure);
    assert_eq!(d.location, Some((2, 8)));
    assert!(
        d.message_lossy()
            .starts_with("TypeError: Cannot read properties of null (reading 'y')")
    );
}

#[test]
fn deep_input_does_not_overflow() {
    let rt = Runtime::make();
    let nested = format!("return {}1{}", "(".repeat(1_000), ")".repeat(1_000));
    assert!(run(&rt, &nested).result.is_ok());
    let chain = format!("return {}1", "1+".repeat(100_000));
    assert_eq!(
        run(&rt, &chain).result.unwrap_err().kind,
        DiagnosticKind::ParseError
    );
    let recursion = run(&rt, "const f = (n) => [n].map((x) => f(x + 1)); f(0)")
        .result
        .unwrap_err();
    assert!(
        recursion
            .message_lossy()
            .contains("Maximum call stack size exceeded")
    );
}

#[test]
fn every_deep_form_compiles_without_overflow() {
    let rt = Runtime::make();
    let forms = [
        ("return ", "!", "1"),
        ("return ", "`${", "1}`"),
        ("return ", "() => ", "1"),
        ("let a = 1; ", "if (a) a = 1; else ", "a = 2; return a"),
        ("let a = 1;\n", "if (a)\n", "a = 2; return a"),
    ];
    for (head, form, tail) in forms {
        let code = format!("{head}{}{tail}", form.repeat(900));
        let code = code.replace("1}`", &format!("1{}", "}`".repeat(900)));
        assert!(run(&rt, &code).result.is_ok(), "{form:?}");
    }
}

#[test]
fn deep_programs_compile_off_a_small_caller_stack() {
    let code = format!("return {}1", "!".repeat(1_500));
    let result = std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(move || {
            let rt = Runtime::make();
            let program = rt.program(&code, &ProgramOptions::new());
            program.run().unwrap().json()
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(result.unwrap(), json!(true));
}

/// Programs nested far past the limit, some disguised from a cheap scan by `/`s that may be regexes or divisions, end
/// with a diagnostic or an outcome. A native stack overflow would abort this test process instead.
#[test]
fn deliberately_deep_programs_end_cleanly() {
    let n = 20_000;
    let parens = format!("{}1{}", "(".repeat(n), ")".repeat(n));
    let programs = [
        format!("return {parens}"),
        format!("return {}1", "!".repeat(n)),
        format!("return {}1", "typeof ".repeat(n)),
        format!("return {}1{}", "[".repeat(n), "]".repeat(n)),
        format!("return {}1{}", "`${".repeat(n), "}`".repeat(n)),
        format!("return {}1", "() => ".repeat(n)),
        format!("{}{}return 1", "{".repeat(n), "}".repeat(n)),
        format!("let a = 1; {}a = 2", "if (a) a = 1; else ".repeat(n / 2)),
        format!("let a = 1, g = 1; a++ / {parens} / g"),
        format!("let await = 1, g = 1; await / {parens} / g"),
        format!("function f(s) {{ if (s) {{}} /}}/.test(s); return {parens} }}"),
        format!("// note\u{2028}{parens}"),
        format!("return typeof\u{a0}{}1", "typeof\u{a0}".repeat(n)),
    ];
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(move || {
            let rt = Runtime::make();
            for code in &programs {
                let outcome = run(&rt, code);
                let ended = match &outcome.result {
                    Ok(_) => true,
                    Err(d) => d.kind == DiagnosticKind::ParseError,
                };
                assert!(ended, "{}: {:?}", &code[..40], outcome.result);
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn bindings_are_globals_programs_can_shadow() {
    let mut bindings = serde_json::Map::new();
    bindings.insert("n".into(), Json::from(4));
    let outcome = Runtime::make().execute_with(
        "const m = n * 2; { const n = 1; return [m, n] }",
        &ProgramOptions::new().bindings(bindings),
    );
    assert_eq!(outcome.result.unwrap(), json!([8, 1]));
}

#[test]
fn string_building_does_not_alias() {
    let code = "let s = ''; const parts = []; for (let i = 0; i < 3; i++) { s += i; parts.push(s) } return parts";
    assert_eq!(
        run(&Runtime::make(), code).result.unwrap(),
        json!(["0", "01", "012"])
    );
}

/// Rust text can't hold a lone surrogate, so where the reference hands the host and the outcome the surrogate
/// itself, these get U+FFFD; inside the program it stays a surrogate.
#[test]
fn lone_surrogates_reach_the_host_unchanged() {
    let (rt, seen) = echo();
    let outcome = run(
        &rt,
        r#"const h = "\ud83d"
        const back = echo({ [h]: h + "x" })
        return [Object.keys(back)[0] === h, back[h] === h + "x", back[h].length, (h + "\ude00").isWellFormed()]"#,
    );
    assert_eq!(outcome.result.unwrap(), json!([true, true, 2, true]));
    let seen = seen.lock().unwrap()[0].clone();
    let HostValue::Object(fields) = seen else {
        panic!("not an object");
    };
    assert_eq!(fields[0].0, HostString::from_utf16(&[0xd83d]));
    assert!(!fields[0].0.is_well_formed());
    assert_eq!(fields[0].0.to_string_lossy(), "\u{fffd}");
    assert!(
        matches!(&fields[0].1, HostValue::String(s) if s.to_utf16().as_ref() == [0xd83d, u16::from(b'x')])
    );
}

#[test]
fn host_text_keeps_the_last_code_point() {
    let rt = Runtime::make().globals(|_| {
        [(
            "max",
            HostFunction::new_async(|_, _| async { Ok(HostValue::from("a\u{10ffff}b")) }),
        )]
    });
    let outcome = run(
        &rt,
        r#"const s = await max()
        return [s, s.length, s.codePointAt(1), s.isWellFormed(), s === "a\u{10ffff}b", JSON.stringify(s).length]"#,
    );
    assert_eq!(
        outcome.result.unwrap(),
        json!(["a\u{10ffff}b", 4, 0x10ffff, true, true, 6])
    );
}

#[test]
fn uncaught_lone_surrogates_are_kept_in_diagnostics() {
    let outcome = run(&Runtime::make(), r#"throw new TypeError("bad \udc00")"#);
    let d = outcome.result.unwrap_err();
    let expected: Vec<u16> = "TypeError: bad "
        .encode_utf16()
        .chain([0xdc00])
        .chain("\n    at <program>:1:7".encode_utf16())
        .collect();
    assert_eq!(d.message, HostString::from_utf16(&expected));
    assert_eq!(
        d.message_lossy(),
        "TypeError: bad \u{fffd}\n    at <program>:1:7"
    );
}

#[test]
fn sparse_arrays_visit_only_their_elements() {
    // The reference gives these results after walking all 30 million indexes, too slowly for a conformance case.
    let outcome = run(
        &Runtime::make(),
        r#"const a = []; a[30000000] = 2; a[1] = 1
        const b = []; b[30000000] = "z"; b[0] = "a"
        return [a.reduce((s, x) => s + x, 0), a.reduceRight((s, x, i) => s + "," + i, ""), a.some((x) => x === 2), a.every((x) => x > 0), [b].flat(), [0].flatMap(() => b)]"#,
    );
    assert_eq!(
        outcome.result.unwrap(),
        json!([3, ",30000000,1", true, true, ["a", "z"], ["a", "z"]])
    );
}

#[test]
fn built_ins_that_recurse_on_deep_values_throw_a_range_error_instead_of_overflowing() {
    // On the mobile wrapper's live-run thread, 1 MiB, in a debug build too: they stop at the run's stack budget.
    let deep = || {
        let rt = Runtime::make();
        [
            "let m = new Map(); for (let i = 0; i < 100000; i++) m = new Map([[m, m]]); return structuredClone(m)",
            "let a = []; for (let i = 0; i < 100000; i++) a = [{ a }]; return structuredClone(a)",
            "return JSON.parse('['.repeat(100000) + ']'.repeat(100000))",
            r#"return JSON.parse('{"a":'.repeat(100000) + '1' + '}'.repeat(100000))"#,
        ]
        .map(|code| run(&rt, code).result.unwrap_err().message_lossy())
    };
    let messages = std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(deep)
        .unwrap()
        .join()
        .unwrap();
    for m in messages {
        assert!(
            m.starts_with("RangeError: Maximum call stack size exceeded"),
            "{m}"
        );
    }
    // JSON 256 deep still parses within the budget, in a debug build too, nested in calls.
    let outcome = run(
        &Runtime::make(),
        r#"const parse = (n) => [JSON.parse("[".repeat(n) + "]".repeat(n)).length, typeof JSON.parse('{"a":'.repeat(n) + "1" + "}".repeat(n)).a]
        return [1].map(() => parse(256))[0]"#,
    );
    assert_eq!(outcome.result.unwrap(), json!([1, "object"]));
    // A structured clone of many objects copies each once, keeping what they share.
    let outcome = run(
        &Runtime::make(),
        "const shared = {}; const a = Array.from({ length: 200000 }, (_, i) => ({ i, shared }))
        const b = structuredClone(a); return [b.length, b[7].i, b[0].shared === b[199999].shared, b[0].shared !== shared]",
    );
    assert_eq!(outcome.result.unwrap(), json!([200000, 7, true, true]));
}

// A `HostString` keeps a short string inline and a longer one on the heap: the same text is one string, with one
// hash, however it was made and on either side of that length.
#[test]
fn host_strings_compare_and_hash_by_their_text() {
    let texts = [
        "",
        "a",
        "0123456789012345678901",
        "01234567890123456789012",
        "01234567890123456789\u{e9}",
        "012345678901234567890\u{e9}",
        "\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}",
    ];
    for text in texts {
        let units: Vec<u16> = text.encode_utf16().collect();
        let forms = [
            HostString::from(text),
            HostString::from(text.to_owned()),
            HostString::from(&text.to_owned()),
            HostString::from_utf16(&units),
        ];
        for form in &forms {
            assert_eq!(form.as_str(), Some(text));
            assert_eq!(form, &forms[0]);
            assert_eq!(*form, text);
            assert_eq!(form.to_utf16().as_ref(), &units[..]);
            assert_eq!(form.clone().into_string().as_deref(), Ok(text));
        }
        let distinct: std::collections::HashSet<HostString> = forms.into_iter().collect();
        assert_eq!(distinct.len(), 1, "{text:?}");
    }
    let lone = HostString::from_utf16(&[0xd800]);
    assert_eq!(lone.as_str(), None);
    assert_ne!(lone, HostString::from(""));
    assert_eq!(lone.to_string_lossy(), "\u{fffd}");
    assert!(lone.into_string().is_err());
}

// A BigInt lies in [-2^N, 2^N) for N = 2^20 - 64; a literal past that fails to parse, at its start (as dev's #118).
#[test]
fn bigint_literal_past_the_range_fails_to_parse() {
    let rt = Runtime::make();
    let zeros = "0".repeat(((1 << 20) - 64) / 4);
    let e = run(&rt, &format!("0x1{zeros}n")).result.unwrap_err();
    assert_eq!(e.kind, DiagnosticKind::ParseError);
    assert_eq!(e.location, Some((1, 1)));
    assert!(
        e.message
            .to_string_lossy()
            .starts_with("RangeError: Maximum BigInt size exceeded")
    );
    // 2^N - 1 is in range.
    let fs = "f".repeat(((1 << 20) - 64) / 4);
    assert!(run(&rt, &format!("void 0x{fs}n")).result.is_ok());
}

#[test]
fn property_hint_ic_preserves_semantics_across_shapes_accessors_and_threads() {
    let rt = Runtime::make();
    // Same GetProp / GetMethod sites observing polymorphic shapes, slot shifts, shadowing,
    // accessors, pending error stacks, built-in accessors, and restricted function properties.
    let outcome = run(
        &rt,
        r#"
        const readX = (o) => o.x;
        const readNope = (o) => o.nope;
        const callM = (o) => o.m();
        // Keep `x` at slot 1 on `proto` so `c.x = 40` (slot 0 on `c`) tests mismatched-index shadowing.
        const proto = { a: 0, x: 10, m() { return this.x + 1; } };
        const a = { a: 1, x: 2 };
        const b = { x: 3, a: 4 };
        const c = Object.create(proto);
        const nullProto = Object.create(null);
        const out = [readX(a), readX(b), readX(c), callM(c)];
        // Missed reads: 1-level (Object.prototype), null-proto, and 2-level chain.
        out.push(readNope(a) === undefined, readNope(nullProto) === undefined, readNope(c) === undefined);
        // Shift slot order via delete + re-insert, then replace own data prop with getter.
        delete a.a;
        out.push(readX(a));
        Object.defineProperty(a, "x", { get() { return 99; }, configurable: true });
        out.push(readX(a));
        // Warm IC on proto slot 1, then shadow with own slot 0, then delete own to reveal proto again.
        out.push(readX(c));
        c.x = 40;
        out.push(readX(c), callM(c));
        delete c.x;
        out.push(readX(c));
        // Replace prototype data property with an accessor after warming the IC.
        Object.defineProperty(proto, "x", { get() { return 77; }, configurable: true });
        out.push(readX(c));
        // Un-awaited Promise receiver must still reject missing properties instead of returning undefined.
        const p = Promise.resolve(1);
        let promiseThrew = false;
        try { void readNope(p); } catch (e) { promiseThrew = e instanceof Error && e.message.includes("un-awaited Promise"); }
        out.push(promiseThrew, typeof p.then);
        // Pending error stack, virtual function/array/collection properties, restricted caller/arguments.
        const readStack = (o) => o.stack;
        const plain = { stack: "plain" };
        const err = new Error("boom");
        const inheritedErr = Object.create(new Error("sub"));
        out.push(readStack(plain), readStack(err).startsWith("Error: boom"), readStack(inheritedErr).startsWith("Error: sub"));
        const readRestricted = (f) => {
            let threw = 0;
            try { void f.caller; } catch (e) { if (e instanceof TypeError) threw++; }
            try { void f.arguments; } catch (e) { if (e instanceof TypeError) threw++; }
            return threw;
        };
        const fn = function named(p, q) { return p + q; };
        out.push(readRestricted(fn), readRestricted(Function.prototype), fn.name, fn.length);
        const m = new Map([["k", 1]]);
        const s = new Set([1, 2]);
        const arr = [10, 20];
        out.push(m.size, s.size, arr.length, arr.push(30), arr.length);
        return out;
        "#,
    );
    assert_eq!(
        outcome.result.unwrap(),
        json!([
            2, 3, 10, 11, true, true, true, 2, 99, 10, 40, 41, 10, 77, true, "function", "plain",
            true, true, 2, 2, "named", 2, 1, 2, 2, 3, 3
        ])
    );

    // A CompiledProgram's per-instruction IC is safe to share across threads concurrently.
    let compiled = rt
        .compile(
            r#"
            const read = (o) => o.v;
            const s1 = { a: 1, v: 10 };
            const s2 = { v: 20, b: 2 };
            const s3 = Object.create({ v: 30 });
            let sum = 0;
            for (let i = 0; i < 200; i++) sum += read(s1) + read(s2) + read(s3);
            return sum;
            "#,
        )
        .unwrap();
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let rt = rt.clone();
            let compiled = compiled.clone();
            std::thread::spawn(move || rt.execute(&compiled).result.unwrap())
        })
        .collect();
    for h in handles {
        assert_eq!(h.join().unwrap(), json!(12000));
    }
}

#[test]
fn inline_math_and_numeric_ops_match_ecma262() {
    let rt = Runtime::make();
    let code = r#"
        const checks = [];
        const ok = (name, cond) => { if (!cond) checks.push(name); };

        // 1-arg Math.* fast path: normal, -0/+0, NaN, +/-Infinity
        ok("floor normal", Math.floor(3.7) === 3 && Math.floor(-3.2) === -4);
        ok("floor zeros", Object.is(Math.floor(-0), -0) && Object.is(Math.floor(0), 0));
        ok("floor special", Number.isNaN(Math.floor(NaN)) && Math.floor(Infinity) === Infinity && Math.floor(-Infinity) === -Infinity);

        ok("ceil normal", Math.ceil(3.2) === 4 && Math.ceil(-3.7) === -3);
        ok("ceil zeros", Object.is(Math.ceil(-0.5), -0) && Object.is(Math.ceil(-0), -0) && Object.is(Math.ceil(0), 0));
        ok("ceil special", Number.isNaN(Math.ceil(NaN)) && Math.ceil(Infinity) === Infinity && Math.ceil(-Infinity) === -Infinity);

        ok("trunc normal", Math.trunc(3.7) === 3 && Math.trunc(-3.7) === -3);
        ok("trunc zeros", Object.is(Math.trunc(-0.5), -0) && Object.is(Math.trunc(-0), -0) && Object.is(Math.trunc(0), 0));
        ok("trunc special", Number.isNaN(Math.trunc(NaN)) && Math.trunc(Infinity) === Infinity && Math.trunc(-Infinity) === -Infinity);

        ok("round ties", Math.round(0.5) === 1 && Math.round(2.5) === 3 && Math.round(-1.5) === -1 && Math.round(-0.5000000000000001) === -1);
        ok("round 0.5 next_down", Object.is(Math.round(0.49999999999999994), 0));
        ok("round -0.5", Object.is(Math.round(-0.5), -0) && Object.is(Math.round(-0.1), -0) && Object.is(Math.round(-0), -0) && Object.is(Math.round(0), 0));
        ok("round large", Math.round(4503599627370495.5) === 4503599627370496 && Math.round(4503599627370496) === 4503599627370496);
        ok("round special", Number.isNaN(Math.round(NaN)) && Math.round(Infinity) === Infinity && Math.round(-Infinity) === -Infinity);

        ok("abs", Math.abs(-5.5) === 5.5 && Object.is(Math.abs(-0), 0) && Math.abs(-Infinity) === Infinity && Number.isNaN(Math.abs(NaN)));
        ok("sqrt", Math.sqrt(9) === 3 && Object.is(Math.sqrt(-0), -0) && Object.is(Math.sqrt(0), 0) && Number.isNaN(Math.sqrt(-1)) && Math.sqrt(Infinity) === Infinity);
        ok("sin", Object.is(Math.sin(-0), -0) && Object.is(Math.sin(0), 0) && Math.abs(Math.sin(Math.PI / 2) - 1) < 1e-15 && Number.isNaN(Math.sin(Infinity)));
        ok("cos", Math.cos(-0) === 1 && Math.cos(0) === 1 && Math.abs(Math.cos(Math.PI) + 1) < 1e-15 && Number.isNaN(Math.cos(-Infinity)));
        ok("log", Math.log(1) === 0 && Math.log(0) === -Infinity && Math.log(-0) === -Infinity && Number.isNaN(Math.log(-1)) && Math.log(Infinity) === Infinity);
        ok("fround", Object.is(Math.fround(-0), -0) && Object.is(Math.fround(0), 0) && Math.fround(1.337) === 1.3370000123977661 && Math.fround(Infinity) === Infinity && Number.isNaN(Math.fround(NaN)));

        // 2-arg Math.* fast path: min, max, imul
        ok("min order", Math.min(2, 5) === 2 && Math.min(5, 2) === 2 && Math.min(-Infinity, 0) === -Infinity && Math.min(Infinity, 5) === 5);
        ok("min signed zero", Object.is(Math.min(0, -0), -0) && Object.is(Math.min(-0, 0), -0) && Object.is(Math.min(0, 0), 0) && Object.is(Math.min(-0, -0), -0));
        ok("min NaN", Number.isNaN(Math.min(1, NaN)) && Number.isNaN(Math.min(NaN, 1)) && Number.isNaN(Math.min(NaN, NaN)));

        ok("max order", Math.max(2, 5) === 5 && Math.max(5, 2) === 5 && Math.max(Infinity, 0) === Infinity && Math.max(-Infinity, -5) === -5);
        ok("max signed zero", Object.is(Math.max(-0, 0), 0) && Object.is(Math.max(0, -0), 0) && Object.is(Math.max(-0, -0), -0) && Object.is(Math.max(0, 0), 0));
        ok("max NaN", Number.isNaN(Math.max(1, NaN)) && Number.isNaN(Math.max(NaN, 1)) && Number.isNaN(Math.max(NaN, NaN)));

        ok("imul", Math.imul(0xffffffff, 5) === -5 && Math.imul(0xfffffffe, 5) === -10 && Object.is(Math.imul(-0, 1), 0) && Math.imul(NaN, 5) === 0 && Math.imul(Infinity, 5) === 0);

        // Hoisted aliases (direct function calls without property lookup)
        const FLOOR = Math.floor, MIN = Math.min, MAX = Math.max, SQRT = Math.sqrt;
        ok("hoisted", FLOOR(9.9) === 9 && Object.is(MIN(0, -0), -0) && Object.is(MAX(-0, 0), 0) && SQRT(16) === 4);

        // Fallbacks: non-numeric args, valueOf side effects, arity != 1/2, overridden property
        let side = 0;
        const box = { valueOf() { side++; return 3.7; } };
        ok("non-num str", Math.floor("3.7") === 3 && Math.min("2", "1") === 1 && Math.max(null, -1) === 0);
        ok("non-num obj", Math.floor(box) === 3 && side === 1);
        ok("arity fallback", Math.min(1, 2, 3) === 1 && Math.min(4) === 4 && Math.min() === Infinity && Math.max(1, 5, 3) === 5 && Math.max() === -Infinity && Math.floor(3.7, 99) === 3 && Number.isNaN(Math.floor()));

        const origFloor = Math.floor;
        Math.floor = (x) => x + 100;
        ok("override", Math.floor(3.7) === 103.7 && origFloor(3.7) === 3);
        Math.floor = origFloor;

        // BigInt rejection, bound Math / chained bind, and Generator.prototype.next fast path + fallback
        let bigintThrew = false;
        try { Math.floor(1n); } catch (e) { bigintThrew = e instanceof TypeError; }
        ok("bigint throws", bigintThrew);
        const boundMin = Math.min.bind(null, 5);
        const chained = ((a, b, c) => a + b + c).bind(null, 1).bind(null, 2);
        ok("bound", boundMin(2) === 2 && boundMin(9) === 5 && chained(3) === 6);
        function* gen() { const x = yield 10; return x + 1; }
        const g = gen();
        const r1 = g.next();
        const r2 = g.next(41);
        let badGenThrew = false;
        try { g.next.call({}); } catch (e) { badGenThrew = e instanceof TypeError; }
        ok("gen next", r1.value === 10 && !r1.done && r2.value === 42 && r2.done && badGenThrew);

        // Inline num_op! arithmetic and GetLocal2 with numbers & strings
        let a = 15, b = 4;
        ok("num_op", (a - b) === 11 && (a * b) === 60 && (a / b) === 3.75 && (a % b) === 3 && (2 ** 10) === 1024);
        ok("num_op fallback", ("6" * "7") === 42 && ("10" - "3") === 7);
        let s1 = "hel", s2 = "lo";
        s1 += "p";
        let joined = s1 + s2;
        ok("getlocal2 str", joined === "helplo" && s1 === "help");

        return checks;
    "#;
    assert_eq!(run(&rt, code).result.unwrap(), json!([]));
}

#[test]
fn set_prop_ic_and_length_fast_path_soundness() {
    let rt = Runtime::make();

    // 1. Monomorphic & polymorphic SetProp IC hits, assignment expression results, and slot shifts via delete.
    let outcome = run(
        &rt,
        r#"
        function update(o, v) {
            const ret = (o.x = v);
            o.y = ret * 2;
            return ret;
        }
        const blocks = [];
        for (let i = 0; i < 16; i++) {
            blocks.push({ a: i, x: 0, y: 0, asleep: false });
        }
        let sum = 0;
        for (let step = 0; step < 50; step++) {
            for (let i = 0; i < blocks.length; i++) {
                const b = blocks[i];
                sum += update(b, step + i);
                b.asleep = (step & 1) === 1;
            }
        }
        // Polymorphic shapes at the same warmed SetProp site (x at slot 0, 1, 2, 3).
        const s0 = { x: 0, y: 0 };
        const s1 = { pad1: 1, x: 0, y: 0 };
        const s2 = { pad1: 1, pad2: 2, y: 0, x: 0 };
        const s3 = { pad1: 1, pad2: 2, pad3: 3, x: 0, y: 0 };
        for (const s of [s0, s1, s2, s3, s0, s2, s1, s3]) {
            update(s, 7);
        }
        // Slot shift via delete + re-insert on the same object.
        const shifted = { first: 1, x: 10, y: 20 };
        update(shifted, 11);
        delete shifted.first;
        update(shifted, 12);
        return [
            sum,
            blocks[15].x,
            blocks[15].y,
            blocks[15].asleep,
            s0.x + s1.x + s2.x + s3.x,
            s0.y + s1.y + s2.y + s3.y,
            shifted.x,
            shifted.y,
        ];
        "#,
    );
    assert_eq!(
        outcome.result.unwrap(),
        json!([25600, 64, 128, true, 28, 56, 12, 24])
    );

    // 2. Frozen, sealed, non-writable, and accessor properties after warming up the same SetProp site.
    let outcome = run(
        &rt,
        r#"
        function writeX(o, v) {
            o.x = v;
        }
        function catchWrite(o, v) {
            try {
                writeX(o, v);
                return "ok";
            } catch (e) {
                return e.name;
            }
        }
        // Warm up the IC slot for `o.x = v` at index 1.
        const warm = { k: 0, x: 1 };
        for (let i = 0; i < 10; i++) writeX(warm, i);

        // Frozen object with `x` at the SAME index 1.
        const frozen = Object.freeze({ k: 0, x: 42 });
        const frozenRes = catchWrite(frozen, 99);

        // Sealed object: existing writable prop succeeds; new prop throws TypeError.
        const sealed = Object.seal({ k: 0, x: 10 });
        const sealedExisting = catchWrite(sealed, 55);
        const sealedNew = (() => {
            try {
                sealed.z = 1;
                return "ok";
            } catch (e) {
                return e.name;
            }
        })();

        // Object.defineProperty changing an existing data prop IN-PLACE at the SAME slot index (1).
        const mutated = { k: 0, x: 1 };
        writeX(mutated, 2);
        Object.defineProperty(mutated, "x", { writable: false });
        const roRes = catchWrite(mutated, 3);

        // Change data prop in-place at index 1 to accessor with setter.
        let setterLog = [];
        const toAccessor = { k: 0, x: 1 };
        writeX(toAccessor, 5);
        Object.defineProperty(toAccessor, "x", {
            get() { return setterLog.length; },
            set(v) { setterLog.push(v); },
            configurable: true,
        });
        writeX(toAccessor, 77);
        writeX(toAccessor, 88);

        // Change accessor in-place at index 1 to getter-only accessor.
        Object.defineProperty(toAccessor, "x", {
            get() { return 123; },
            set: undefined,
            configurable: true,
        });
        const getterOnlyRes = catchWrite(toAccessor, 99);

        return [
            warm.x,
            frozenRes,
            frozen.x,
            sealedExisting,
            sealed.x,
            sealedNew,
            roRes,
            mutated.x,
            setterLog,
            getterOnlyRes,
            toAccessor.x,
        ];
        "#,
    );
    assert_eq!(
        outcome.result.unwrap(),
        json!([
            9,
            "TypeError",
            42,
            "ok",
            55,
            "TypeError",
            "TypeError",
            2,
            [77, 88],
            "TypeError",
            123
        ])
    );

    // 3. Array.length reads & writes (dense, truncation, growth, sparse, frozen, custom own property).
    let outcome = run(
        &rt,
        r#"
        function getLen(v) {
            return v.length;
        }
        const a = [10, 20, 30, 40];
        const l0 = getLen(a);
        a.length = 2;
        const l1 = getLen(a);
        const truncElem = a[2];
        a.length = 5;
        const l2 = getLen(a);
        // Custom own property on an array hits SetProp IC safely without affecting length.
        a.tag = 1;
        a.tag = 42;
        // Sparse array must read length from own property, not dense prefix.
        const sp = [];
        sp[30000000] = 7;
        const spLen = getLen(sp);
        // Frozen array refuses length mutation and custom property mutation.
        const fa = Object.freeze([1, 2, 3]);
        let faLenErr = "";
        try { fa.length = 0; } catch (e) { faLenErr = e.name; }
        // Non-array/non-string objects with `.length` (plain, getter, function, typed array).
        const plain = { length: 17 };
        const withGetter = { get length() { return 99; } };
        const fn = (x, y, z) => x + y + z;
        const u8 = new Uint8Array(6);
        return [
            l0, l1, truncElem === undefined, l2, a.tag, spLen, faLenErr, fa.length,
            getLen(plain), getLen(withGetter), getLen(fn), getLen(u8),
        ];
        "#,
    );
    assert_eq!(
        outcome.result.unwrap(),
        json!([4, 2, true, 5, 42, 30000001, "TypeError", 3, 17, 99, 3, 6])
    );

    // 4. String `.length` (empty, ASCII, BMP non-ASCII, surrogate pairs, concatenation, lone surrogate).
    let outcome = run(
        &rt,
        r#"
        function strLen(s) {
            return s.length;
        }
        const empty = "";
        const ascii = "hello";
        const bmp = "caf\u00e9";
        const emoji = "\u{1F600}";
        const mixed = "a" + emoji + "b";
        const lone = "\uD800";
        return [
            strLen(empty),
            strLen(ascii),
            strLen(bmp),
            strLen(emoji),
            strLen(mixed),
            strLen(lone),
        ];
        "#,
    );
    assert_eq!(outcome.result.unwrap(), json!([0, 5, 4, 2, 4, 1]));

    // 5. Circular object assignment after warming up SetProp with primitives must still throw.
    let outcome = run(
        &rt,
        r#"
        function setNext(o, v) {
            o.next = v;
        }
        const node = { next: 0 };
        for (let i = 0; i < 10; i++) setNext(node, i);
        try {
            setNext(node, node);
            return "allowed";
        } catch (e) {
            return e.name;
        }
        "#,
    );
    assert_eq!(outcome.result.unwrap(), json!("TypeError"));

    // 6. Writing `.next` on ArrayIterator.prototype through a warmed SetProp site clears `arrays_walked`.
    let outcome = run(
        &rt,
        r#"
        function setNext(o, v) {
            o.next = v;
        }
        const dummy = { next: 0 };
        setNext(dummy, 1);
        setNext(dummy, 2);
        const iterProto = Object.getPrototypeOf([][Symbol.iterator]());
        let calls = 0;
        setNext(iterProto, function () {
            calls++;
            return calls <= 2 ? { value: calls * 10, done: false } : { value: undefined, done: true };
        });
        const out = [];
        for (const x of [1, 2, 3]) out.push(x);
        return out;
        "#,
    );
    assert_eq!(outcome.result.unwrap(), json!([10, 20]));
}

#[test]
fn loop_and_elem_superinstructions_preserve_spec_semantics() {
    let rt = Runtime::make();

    // Critical ECMA-262 evaluation-order check: RHS mutating index/array MUST NOT fuse into SetElemLocalOff.
    let out = run(
        &rt,
        r#"
        let a = [0, 0, 0, 0, 0, 0, 0];
        let i = 0;
        a[i + 1] = (i = 5, 99);
        let b = [0, 0, 0, 0];
        let j = 0;
        b[j + 1] = ++j;
        let log = [];
        let n = null;
        let k = 0;
        let err = "";
        try {
            n[k + 1] = (log.push("rhs"), 42);
        } catch (e) {
            err = e.name;
        }
        return [a[1], a[6], i, b[1], b[2], j, log.length, err];
        "#,
    );
    assert_eq!(
        out.result.unwrap(),
        json!([99, 0, 5, 1, 0, 1, 0, "TypeError"])
    );

    // TypedArray and dense Array fast paths + out-of-bounds + holes + accessors + non-num slow paths.
    let out = run(
        &rt,
        r#"
        const buf = new Uint8Array(12);
        let at = 0;
        for (let x = 0; x <= 2; x++) {
            buf[at] = x * 10 + 1;
            buf[at + 1] = x * 10 + 2;
            buf[at + 2] = x * 10 + 3;
            buf[at + 3] = x * 10 + 4;
            at += 4;
        }
        let sum = 0;
        let p = 0;
        const limit = 12;
        while (p < limit) {
            sum += buf[p] + buf[p + 1] + buf[p + 2] + buf[p + 3];
            p += 4;
        }
        const oobRead = buf[p];
        buf[p] = 77;

        // Dense array write + hole fallback + setter in statement position (must keep stack balanced).
        const arr = [1, 2, 3, 4];
        let idx = 1;
        arr[idx] = 20;
        arr[idx + 1] = 30;
        const setterLog = [];
        const obj = {
            set 2(v) { setterLog.push(v); },
            get 2() { return 200; }
        };
        obj[idx + 1] = 55;
        const readGetter = obj[idx + 1];

        // String index with offset: "2" + 1 === "21", NOT 3!
        const dict = { "21": 420, "3": -1 };
        let sk = "2";
        const strOffRead = dict[sk + 1];
        dict[sk + 1] = 421;
        const strOffAfter = dict["21"];

        // Object index with custom valueOf on GetElemLocalOff & SetElemLocalOff.
        let convOrder = [];
        const keyObj = { valueOf() { convOrder.push("k"); return 1; } };
        const box = [10, 20, 30, 40];
        const convRead = box[keyObj + 1];
        box[keyObj + 2] = 999;

        return [
            sum,
            oobRead === undefined,
            arr[1],
            arr[2],
            setterLog,
            readGetter,
            strOffRead,
            strOffAfter,
            convRead,
            box[3],
            convOrder,
        ];
        "#,
    );
    assert_eq!(
        out.result.unwrap(),
        json!([150, true, 20, 30, [55], 200, 420, 421, 30, 999, ["k", "k"]])
    );

    // AddLocalI / SubLocalI / DecLocal fast & slow paths (including string concat, BigInt, -0, const error).
    let out = run(
        &rt,
        r#"
        let n = 10;
        n += 4;
        n -= 3;
        n--;
        n += -2;
        n -= -5;
        let s = "5";
        s += 4;
        let s2 = "5";
        s2 -= 1;
        let s3 = "5";
        s3--;
        let b = 5n;
        b--;
        let negZeroAdd = -0;
        negZeroAdd += 0;
        let negZeroSub = -0;
        negZeroSub -= 0;
        let bigAddErr = "";
        try { let bg = 1n; bg += 4; } catch (e) { bigAddErr = e.name; }
        let bigSubErr = "";
        try { let bg = 1n; bg -= 4; } catch (e) { bigSubErr = e.name; }
        let constErr = "";
        try { const c = 1; c += 4; } catch (e) { constErr = e.name; }
        return [
            n,
            s,
            s2,
            s3,
            b.toString(),
            Object.is(negZeroAdd, 0),
            Object.is(negZeroSub, -0),
            bigAddErr,
            bigSubErr,
            constErr,
        ];
        "#,
    );
    assert_eq!(
        out.result.unwrap(),
        json!([
            13,
            "54",
            4,
            4,
            "4",
            true,
            true,
            "TypeError",
            "TypeError",
            "TypeError"
        ])
    );

    // JumpIfFalseLtLocal / JumpIfFalseLeLocal edge cases (NaN, strings, left-to-right valueOf).
    let out = run(
        &rt,
        r#"
        let order = [];
        const la = { valueOf() { order.push("a"); return 1; } };
        const lb = { valueOf() { order.push("b"); return 2; } };
        let hitLt = false;
        if (la < lb) { hitLt = true; }
        let hitLe = false;
        if (lb <= la) { hitLe = true; }
        const nan = NaN;
        const one = 1;
        let nanLt = false;
        if (nan < one) { nanLt = true; }
        let nanLe = false;
        if (one <= nan) { nanLe = true; }
        const sa = "apple";
        const sb = "banana";
        let strLt = false;
        if (sa < sb) { strLt = true; }
        // String builder local compared with object whose valueOf mutates it via += must not alias.
        let bs = "a";
        bs += "b";
        const mutL = { valueOf() { bs += "zzz"; return "abm"; } };
        let bLt = false;
        if (bs < mutL) { bLt = true; }
        let bs2 = "a";
        bs2 += "b";
        const mutR = { valueOf() { bs2 += "zzz"; return "abm"; } };
        let bLe = false;
        if (mutR <= bs2) { bLe = true; }
        return [hitLt, hitLe, nanLt, nanLe, strLt, order, bLt, bs, bLe, bs2];
        "#,
    );
    assert_eq!(
        out.result.unwrap(),
        json!([
            true,
            false,
            false,
            false,
            true,
            ["a", "b", "b", "a"],
            true,
            "abzzz",
            false,
            "abzzz"
        ])
    );

    // Strict ECMA-262 evaluation order: coercing/throwing RHS MUST run AFTER target/key prep.
    let out = run(
        &rt,
        r#"
        const log = [];
        const a = [0, 0, 0];
        const idx = { valueOf() { log.push("idx"); return 0; } };
        const rhs = { valueOf() { log.push("rhs"); return 77; } };
        a[idx + 1] = rhs + 0;

        let rhsCalled = false;
        const rhs2 = { valueOf() { rhsCalled = true; return 1; } };
        let n = null;
        let k = 0;
        let nullErr = "";
        try {
            n[k] = rhs2 + 0;
        } catch (e) {
            nullErr = e.name;
        }

        let divZeroErr = "";
        try {
            n[k] = 1n / 0n;
        } catch (e) {
            divZeroErr = e.name;
        }

        // Primitive prototype setter with custom valueOf key: both pure literal (SetElemLocalOff)
        // and coercing expression (PrepElemLocalOff + SetElemDrop) must invoke the setter cleanly.
        const seen = [];
        Object.defineProperty(Number.prototype, "2", {
            set(v) { seen.push(v); },
            configurable: true,
        });
        try {
            let x = 42;
            const pk = { valueOf() { return 1; } };
            x[pk + 1] = 55;
            x[pk + 1] = 50 + 6;
        } finally {
            delete Number.prototype["2"];
        }

        return [a[1], log, rhsCalled, nullErr, divZeroErr, seen];
        "#,
    );
    assert_eq!(
        out.result.unwrap(),
        json!([
            77,
            ["idx", "rhs"],
            false,
            "TypeError",
            "TypeError",
            [55, 56]
        ])
    );
}

#[test]
fn local_arith_superinstructions_soundness_and_slow_paths() {
    let rt = Runtime::make();

    // ArithLocalL evaluation-order guards: LHS must be read before RHS mutates it.
    let order_cases: &[(&str, serde_json::Value)] = &[
        ("let a = 3; return a + (a = 10);", json!(13)),
        ("let a = 3; return a + (++a);", json!(7)),
        ("let a = 3; return a + (a++);", json!(6)),
        ("let a = 3; return a + (--a);", json!(5)),
        ("let a = 3; return a + (a--);", json!(6)),
        ("let a = 3; return a + (a += 10);", json!(16)),
        ("let a = 0; return a + (a ||= 10);", json!(10)),
        ("let a = 3; return a + (a &&= 10);", json!(13)),
        ("let a = null; return a + (a ??= 10);", json!(10)),
        ("let a = 3; return a - (a = 10);", json!(-7)),
        ("let a = 3; return a + ([a] = [10], 5);", json!(8)),
        (
            "let a = 3; let y; return a + (([y = (a = 9)] = []), 5);",
            json!(8),
        ),
        ("let a = 3; return a + (([a = 9] = []), 5);", json!(8)),
        (
            "let a = 3; return a + (({ x: a } = { x: 10 }), 5);",
            json!(8),
        ),
        ("let a = 3; return a + (({ a } = { a: 10 }), 5);", json!(8)),
        ("let a = 3; return a + (({ a = 10 } = {}), 5);", json!(8)),
        ("let a = 3; return a + ([...a] = [10], 5);", json!(8)),
        (
            "let a = 3; return a + (({ ...a } = { x: 10 }), 5);",
            json!(8),
        ),
        ("let a = 3; return a + (({ [a = 9]: 1 }), 5);", json!(8)),
        (
            "let a = 3; const o = {}; return a + (o[a = 1] = 5);",
            json!(8),
        ),
        (
            "let a = 3; const o = { 3: 0 }; return a + (o[a] = 5);",
            json!(8),
        ),
        (
            "class B {} let a = 3; return a + ((class C extends (a = 9, B) {}), 5);",
            json!(8),
        ),
        (
            "let a = 3; return a + ((class { [a = 9]() {} }), 5);",
            json!(8),
        ),
        (
            "let a = 3; return a + ((class { [a = 9] = 1; }), 5);",
            json!(8),
        ),
        (
            "function tag(s, v) { return v; } let a = 3; return a + tag`${a = 9}`;",
            json!(12),
        ),
        (
            "let a = 3; const o = { f(x) { return x; } }; return a + o?.f(a = 9);",
            json!(12),
        ),
        (
            "let a = 3; function bump() { return 5; } return a + bump();",
            json!(8),
        ),
        (
            "let a = 3; return a + ((() => { let a = 1; a = 99; return 5; })());",
            json!(8),
        ),
    ];
    for (src, expected) in order_cases {
        let out = run(&rt, src);
        assert_eq!(out.result.unwrap(), *expected, "case failed: {src}");
    }

    // Non-commutative ops across ArithLocals, ArithLocalR, and ArithLocalL.
    let non_comm = run(
        &rt,
        r#"
        const a = 10, b = 3, f = () => 3, g = () => 10;
        return [
            a - b, a / b > 3.33, a % b, a < b, a <= b, a > b, a >= b,
            g() - b, g() / b > 3.33, g() % b, g() < b, g() > b,
            a - f(), a / f() > 3.33, a % f(), a < f(), a > f(),
        ];
        "#,
    );
    assert_eq!(
        non_comm.result.unwrap(),
        json!([
            7, true, 1, false, false, true, true, 7, true, 1, false, true, 7, true, 1, false, true,
        ])
    );

    // Non-numeric slow paths: strings (incl. builder safety), NaN, -0.0, BigInt, valueOf, StrictEq/Ne.
    let slow_paths = run(
        &rt,
        r#"
        let s1 = "a", s2 = "b";
        const fStr = () => "c";
        let bld = "hi";
        bld += "!";
        const empty = "";
        const copy1 = empty + bld;
        const copy2 = bld + empty;
        const copy3 = ("" + "") + bld;
        const copy4 = bld + ("" + "");
        bld += "?";

        let nan = NaN, one = 1, nz = -0.0, pz = 0.0;
        const fOne = () => 1;
        const fNz = () => -0.0;

        let b1 = 10n, b2 = 3n;
        const fBig = () => 3n;

        let calls = 0;
        const obj = { valueOf() { calls++; return 7; } };
        const obj2 = { valueOf() { calls++; return 4; } };
        const fObj = () => obj2;
        const seq = obj === obj2;
        const sne = obj !== obj2;
        const seqL = obj === fObj();
        const seqR = fObj() === obj;
        const callsAfterStrict = calls;
        const sumVO = obj + obj2;
        const sumVOL = obj + fObj();
        const sumVOR = fObj() + obj;

        const u = undefined, n = null, t = true, fl = false;
        return [
            s1 + s2, s1 + fStr(), fStr() + s2,
            copy1, copy2, copy3, copy4, bld,
            Number.isNaN(nan + one), nan === nan, nan !== nan, nan < one, nan <= one, nan > one, nan >= one,
            nz === pz, nz !== pz, Object.is(nz + nz, -0), Object.is(nz + fNz(), -0), Object.is(nz % one, -0), Object.is(nz % fOne(), -0),
            String(b1 + b2), String(b1 - b2), String(b1 * b2), String(b1 / b2), String(b1 % b2),
            b1 < b2, b1 > b2, b1 === b1, b1 !== b2, b1 === one,
            String(b1 + fBig()), String(fBig() - b1),
            seq, sne, seqL, seqR, callsAfterStrict, sumVO, sumVOL, sumVOR, calls,
            u === n, u !== n, u === u, n === n, t === fl, t !== fl, t === t,
        ];
        "#,
    );
    assert_eq!(
        slow_paths.result.unwrap(),
        json!([
            "ab", "ac", "cb", "hi!", "hi!", "hi!", "hi!", "hi!?", true, false, true, false, false,
            false, false, true, false, true, true, true, true, "13", "7", "30", "3", "1", false,
            true, true, true, false, "13", "-7", false, true, false, false, 0, 11, 11, 11, 6,
            false, true, true, true, false, true, true,
        ])
    );

    // Captured string local mutated inside valueOf must preserve the already-read LHS.
    let reentrant = run(
        &rt,
        r#"
        let s = "ab";
        s += "cd";
        const o = { valueOf() { s += "!!"; return "XY"; } };
        const res = s + o;
        return [res, s];
        "#,
    );
    assert_eq!(reentrant.result.unwrap(), json!(["abcdXY", "abcd!!"]));

    // Uncaptured string-builder local on ArithLocals / ArithLocalL / ArithLocalR slow paths:
    // builder flag must be cleared before slow-path concatenation so later `+=` cannot alias.
    let uncaptured_builder = run(
        &rt,
        r#"
        const box = { valueOf() { return ""; } };
        const mkBox = () => box;
        let s = "ab";
        s += "cd";
        const a = s + box;
        const b = box + s;
        const c = s + mkBox();
        const d = mkBox() + s;
        s += "!!";
        return [a, b, c, d, s];
        "#,
    );
    assert_eq!(
        uncaptured_builder.result.unwrap(),
        json!(["abcd", "abcd", "abcd", "abcd", "abcd!!"])
    );

    // Left-before-right valueOf evaluation order on <, <=, >, >=, -, % across all 3 fused ops.
    let value_of_order = run(
        &rt,
        r#"
        const log = [];
        const mk = (tag, v) => ({ valueOf() { log.push(tag); return v; } });
        const l = mk("L", 10), r = mk("R", 3);
        const getL = () => l, getR = () => r;
        const res = [
            // ArithLocals
            l < r, l <= r, l > r, l >= r, l - r, l % r,
            // ArithLocalR
            getL() < r, getL() <= r, getL() > r, getL() >= r, getL() - r, getL() % r,
            // ArithLocalL
            l < getR(), l <= getR(), l > getR(), l >= getR(), l - getR(), l % getR(),
        ];
        return [res, log.join("")];
        "#,
    );
    assert_eq!(
        value_of_order.result.unwrap(),
        json!([
            [
                false, false, true, true, 7, 1, false, false, true, true, 7, 1, false, false, true,
                true, 7, 1,
            ],
            "LR".repeat(18),
        ])
    );

    // Deep right-nested local chain compiles in O(1) stack in expr_writes_symbol and runs cleanly.
    let depth = 400;
    let mut deep_src = String::from("let a = 1; return ");
    for _ in 0..depth {
        deep_src.push_str("a + (");
    }
    deep_src.push('a');
    for _ in 0..depth {
        deep_src.push(')');
    }
    deep_src.push(';');
    let deep_out = run(&rt, &deep_src);
    assert_eq!(deep_out.result.unwrap(), json!(depth + 1));
}

#[test]
fn inline_closure_call_semantics_and_frame_cache() {
    let rt = Runtime::make();

    // 1. Strict `this`, method `this`, arrow lexical `this`, fewer/exact/extra args,
    //    `arguments.length`, rest params, class-without-new fallback, async & generator calls.
    let outcome = run(
        &rt,
        r#"
        function warm(a, b) { return a + b; }
        // Populate spare_frames first so subsequent calls exercise the inline closure fast path.
        let sum = 0;
        for (let i = 0; i < 16; i++) sum += warm(i, 1);

        function strictThis() { return this === undefined; }
        const obj = {
            tag: 42,
            method() { return this.tag; },
            makeArrow() { return () => this.tag; },
        };
        const arrow = obj.makeArrow();
        const other = { tag: 99, arrow };

        function padAndArgs(a, b, c) {
            let local;
            return [
                a === undefined ? "U" : a,
                b === undefined ? "U" : b,
                c === undefined ? "U" : c,
                local === undefined ? "U" : local,
                arguments.length,
                arguments[0] === undefined ? "U" : arguments[0],
                arguments[2] === undefined ? "U" : arguments[2],
            ];
        }
        function withRest(a, ...rest) { return [a, rest.length, rest[0] ?? -1]; }

        class Box { constructor(v) { this.v = v; } }
        let classErr = "";
        try { Box(1); } catch (e) { classErr = e.name; }

        function* gen(x) { yield x + 1; yield x + 2; }
        async function addAsync(x, y) { return x + y; }

        const g = gen(10);
        const asyncVal = await addAsync(7, 8);

        return {
            sum,
            plainThisUndef: strictThis(),
            methodThis: obj.method(),
            arrowPlain: arrow(),
            arrowAsMethod: other.arrow(),
            pad0: padAndArgs(),
            pad1: padAndArgs(5),
            pad2: padAndArgs(5, 6),
            pad3: padAndArgs(5, 6, 7),
            pad4: padAndArgs(5, 6, 7, 8),
            rest0: withRest(1),
            rest2: withRest(1, 20, 30),
            classErr,
            genVals: [g.next().value, g.next().value],
            asyncVal,
        };
        "#,
    );
    assert_eq!(
        outcome.result.unwrap().to_json(),
        json!({
            "sum": 136,
            "plainThisUndef": true,
            "methodThis": 42,
            "arrowPlain": 42,
            "arrowAsMethod": 42,
            "pad0": ["U", "U", "U", "U", 0, "U", "U"],
            "pad1": [5, "U", "U", "U", 1, 5, "U"],
            "pad2": [5, 6, "U", "U", 2, 5, "U"],
            "pad3": [5, 6, 7, "U", 3, 5, 7],
            "pad4": [5, 6, 7, "U", 4, 5, 7],
            "rest0": [1, 0, -1],
            "rest2": [1, 2, 20],
            "classErr": "TypeError",
            "genVals": [11, 12],
            "asyncVal": 15,
        })
    );

    // 2. Depth 8 mutual recursion / call chain (all 8 protos hit the 8-slot frame cache)
    //    and depth 10 chain (exercises eviction without corrupting caller frames).
    let outcome = run(
        &rt,
        r#"
        function c0(n) { return n <= 0 ? 1 : c1(n - 1) + 1; }
        function c1(n) { return n <= 0 ? 1 : c2(n - 1) + 2; }
        function c2(n) { return n <= 0 ? 1 : c3(n - 1) + 3; }
        function c3(n) { return n <= 0 ? 1 : c4(n - 1) + 4; }
        function c4(n) { return n <= 0 ? 1 : c5(n - 1) + 5; }
        function c5(n) { return n <= 0 ? 1 : c6(n - 1) + 6; }
        function c6(n) { return n <= 0 ? 1 : c7(n - 1) + 7; }
        function c7(n) { return n <= 0 ? 1 : c0(n - 1) + 8; }

        function d0(x) { return d1(x) + 1; }
        function d1(x) { return d2(x) + 1; }
        function d2(x) { return d3(x) + 1; }
        function d3(x) { return d4(x) + 1; }
        function d4(x) { return d5(x) + 1; }
        function d5(x) { return d6(x) + 1; }
        function d6(x) { return d7(x) + 1; }
        function d7(x) { return d8(x) + 1; }
        function d8(x) { return d9(x) + 1; }
        function d9(x) { return x * 2; }

        let total8 = 0;
        for (let i = 0; i < 40; i++) total8 += c0(16);
        let total10 = 0;
        for (let i = 0; i < 20; i++) total10 += d0(i);
        return [c0(16), total8, total10];
        "#,
    );
    // 2 full cycles of (1+2+3+4+5+6+7+8 = 36) + base 1 = 73.
    // d0(i) = 2*i + 9 -> sum_{i=0..19} (2*i + 9) = 380 + 180 = 560.
    assert_eq!(outcome.result.unwrap().to_json(), json!([73, 2920, 560]));

    // 3. Exact call-stack overflow depth parity (MAX_DEPTH = 10_000 frames above program),
    //    both cold and after spare_frames are pre-populated.
    let outcome = run(
        &rt,
        r#"
        function warm(n) { return n > 0 ? warm(n - 1) : 0; }
        warm(64);
        let depth = 0;
        function rec() {
            depth += 1;
            return rec();
        }
        try {
            rec();
            return ["no-throw", depth];
        } catch (e) {
            return [e.name, e.message, depth];
        }
        "#,
    );
    assert_eq!(
        outcome.result.unwrap().to_json(),
        json!(["RangeError", "Maximum call stack size exceeded", 10_000])
    );
}

#[test]
fn inline_closure_call_suspends_and_resumes_mid_chain() {
    let entered = Arc::new(AtomicBool::new(false));
    let released = Arc::new(AtomicBool::new(false));

    let make_rt = |entered: Option<Arc<AtomicBool>>, released: Option<Arc<AtomicBool>>| {
        Runtime::make().globals(move |_| {
            let e = entered.clone();
            let r = released.clone();
            let r2 = released.clone();
            [
                (
                    "mark",
                    HostFunction::new(move |_, _| {
                        if let Some(flag) = &e {
                            flag.store(true, Ordering::SeqCst);
                        }
                        HostValue::Undefined
                    }),
                ),
                (
                    "held",
                    HostFunction::new(move |_, _| {
                        HostValue::Bool(r.as_ref().is_some_and(|f| !f.load(Ordering::SeqCst)))
                    }),
                ),
                (
                    "tick",
                    HostFunction::new(move |args, _| {
                        let _ = &r2;
                        args.into_iter().next().unwrap_or_default()
                    }),
                ),
            ]
        })
    };

    // Pause deep inside an 8-closure call chain, serialize via to_bytes/from_bytes,
    // and resume in a brand-new Runtime.
    let code = r#"
        function f1(x) { return f2(x + 1) + 10; }
        function f2(x) { return f3(x + 2) + 20; }
        function f3(x) { return f4(x + 3) + 30; }
        function f4(x) { return f5(x + 4) + 40; }
        function f5(x) { return f6(x + 5) + 50; }
        function f6(x) { return f7(x + 6) + 60; }
        function f7(x) { return f8(x + 7) + 70; }
        function f8(x) {
            mark();
            while (held()) {}
            return tick(x + 8);
        }
        // Pre-warm spare frames before the suspended call chain.
        let pre = 0;
        function leaf(a, b) { return a + b; }
        for (let i = 0; i < 8; i++) pre += leaf(i, 1);
        return pre + f1(100);
    "#;

    let rt = make_rt(Some(entered.clone()), Some(released.clone()));
    let program = rt.program(code, &ProgramOptions::new());
    let suspender = program.suspender();
    let (outcome, suspend_res) = thread::scope(|s| {
        let e = entered.clone();
        let r = released.clone();
        let handle = s.spawn(move || {
            while !e.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            let mut res = suspender.suspend(None);
            for _ in 0..1000 {
                match res {
                    Err(err) if !err.running.is_empty() => thread::sleep(Duration::from_millis(1)),
                    _ => break,
                }
                res = suspender.suspend(None);
            }
            r.store(true, Ordering::SeqCst);
            res
        });
        let outcome = program.run_resumable().expect("resumable");
        (outcome, handle.join().unwrap())
    });

    assert!(suspend_res.is_ok(), "suspend failed: {suspend_res:?}");
    let RunOutcome::Suspended(suspended) = outcome else {
        panic!("expected suspended outcome");
    };
    let bytes = to_bytes(&suspended.state);
    let restored = from_bytes(&bytes).expect("from_bytes");
    let fresh_rt = make_rt(None, None);
    let resumed = fresh_rt
        .resume(&restored)
        .expect("resume")
        .run_resumable()
        .expect("resumed");
    let RunOutcome::Done(done) = resumed else {
        panic!("expected completed outcome after resume");
    };
    // pre = sum_{i=0..7} (i + 1) = 36
    // f8 arg = 100 + 1+2+3+4+5+6+7 = 128; f8 returns 136; + 70+60+50+40+30+20+10 = 280 -> 416
    // total = 36 + 416 = 452
    assert_eq!(done.result.unwrap().to_json(), json!(452));
}

#[test]
fn register_arith_and_u8_fast_load_semantics() {
    let rt = Runtime::make();

    // Basic const/let/var declaration initializers and statement-position reassignments,
    // including aliasing (dst == a, dst == b, dst == arr, dst == idx) and non-finite results.
    let outcome = run(
        &rt,
        r#"
        function arithOps(x, y) {
            const sum = x + y;
            const diff = x - y;
            const prod = x * y;
            const quot = x / y;
            let a = x;
            let b = y;
            a = a + b;
            b = a - b;
            a = a * b;
            b = a / b;
            var v = x + y;
            v = v - y;
            const zero = 0;
            const nanVal = zero / zero;
            const infVal = x / zero;
            return [sum, diff, prod, quot, a, b, v, Number.isNaN(nanVal), infVal === Infinity];
        }
        return arithOps(12, 4);
        "#,
    );
    assert_eq!(
        outcome.result.unwrap(),
        json!([16, 8, 48, 3, 192, 16, 12, true, true])
    );

    // const reassignment and named function expression self-binding reassignment must still throw TypeError.
    let outcome = run(
        &rt,
        r#"
        function checkConst() {
            const a = 1;
            const b = 2;
            const c = 3;
            const arr = new Uint8Array([10, 20, 30]);
            const idx = 0;
            const errs = [];
            try { c = a + b; } catch (e) { errs.push(e instanceof TypeError); }
            try { c = a - b; } catch (e) { errs.push(e instanceof TypeError); }
            try { c = a * b; } catch (e) { errs.push(e instanceof TypeError); }
            try { c = a / b; } catch (e) { errs.push(e instanceof TypeError); }
            try { c = arr[idx]; } catch (e) { errs.push(e instanceof TypeError); }
            try { c = arr[idx + 1]; } catch (e) { errs.push(e instanceof TypeError); }
            const f = function selfName(x, y) {
                try { selfName = x + y; return false; } catch (e) { return e instanceof TypeError; }
            };
            errs.push(f(1, 2));
            return errs;
        }
        return checkConst();
        "#,
    );
    assert_eq!(
        outcome.result.unwrap(),
        json!([true, true, true, true, true, true, true])
    );

    // TDZ self-references and pre-declaration writes must still throw ReferenceError.
    let outcome = run(
        &rt,
        r#"
        function checkTdz() {
            const errs = [];
            try {
                const a = 1;
                let x = x + a;
                errs.push(x);
            } catch (e) { errs.push(e instanceof ReferenceError); }
            try {
                const arr = new Uint8Array([1, 2, 3]);
                let i = arr[i];
                errs.push(i);
            } catch (e) { errs.push(e instanceof ReferenceError); }
            try {
                const arr = new Uint8Array([1, 2, 3]);
                let i = arr[i + 1];
                errs.push(i);
            } catch (e) { errs.push(e instanceof ReferenceError); }
            try {
                const a = 1;
                const b = 2;
                z = a + b;
                let z = 0;
                errs.push(z);
            } catch (e) { errs.push(e instanceof ReferenceError); }
            return errs;
        }
        return checkTdz();
        "#,
    );
    assert_eq!(outcome.result.unwrap(), json!([true, true, true, true]));

    // TypedArrays: Uint8Array, Uint8ClampedArray, Int32Array, Float64Array, BigInt64Array,
    // subarray offset views, OOB -> undefined, negative idx + off == 0, off == 255, ArrayBuffer/DataView.
    let outcome = run(
        &rt,
        r#"
        function checkTyped() {
            const u8 = new Uint8Array([10, 20, 30, 40, 255]);
            const u8sub = u8.subarray(1, 4); // [20, 30, 40]
            const u8c = new Uint8ClampedArray([0, 128, 255, 42]);
            const i32 = new Int32Array([-7, 0, 123456]);
            const f64 = new Float64Array([1.5, NaN, -0]);
            const bi64 = new BigInt64Array([9007199254740993n, -5n]);
            const big = new Uint8Array(260);
            big[256] = 99;

            const i0 = 0;
            const i1 = 1;
            const iNeg = -1;
            const iOob = 10;

            const r0 = u8[i0];
            const r1 = u8[i0 + 1];
            const r2 = u8[i0 + 2];
            const r3 = u8[i0 + 3];
            const rOob = u8[iOob];
            const rNeg = u8[iNeg + 1];
            const s0 = u8sub[i0];
            const s2 = u8sub[i0 + 2];
            const sOob = u8sub[i0 + 3];
            const c1 = u8c[i0 + 1];
            const c3 = u8c[i1 + 2];
            const n0 = i32[i0];
            const n2 = i32[i0 + 2];
            const f0 = f64[i0];
            const f1 = f64[i0 + 1];
            const f2 = f64[i0 + 2];
            const b0 = bi64[i0];
            const b1 = bi64[i0 + 1];
            const far = big[i1 + 255];

            // Aliasing: dst == idx and dst == arr
            let idx = 1;
            idx = u8[idx + 1]; // u8[2] == 30
            let arr = [ [42], [99] ];
            let k = 0;
            arr = arr[k];
            const aliased = arr[k];

            // ArrayBuffer / DataView custom property fallback
            const ab = new ArrayBuffer(4);
            ab[0] = 77;
            const ab0 = ab[i0];

            return [
                r0, r1, r2, r3, rOob === undefined, rNeg,
                s0, s2, sOob === undefined,
                c1, c3,
                n0, n2,
                f0, Number.isNaN(f1), Object.is(f2, -0),
                b0 === 9007199254740993n, b1 === -5n,
                far, idx, aliased, ab0,
            ];
        }
        return checkTyped();
        "#,
    );
    assert_eq!(
        outcome.result.unwrap(),
        json!([
            10, 20, 30, 40, true, 10, 20, 40, true, 128, 42, -7, 123456, 1.5, true, true, true,
            true, 99, 30, 42, 77
        ])
    );

    // Sparse arrays, holes, prototype getters, own getters, strings, string-builder safety,
    // string key + offset ("1" + 1 = "11", "1" + 0 = "10"), BigInt arithmetic, optional chaining, nullish base.
    let outcome = run(
        &rt,
        r#"
        function checkSlowPaths() {
            const sparse = [10, , 30];
            Object.defineProperty(Object.prototype, 1, {
                configurable: true,
                get() { return 222; },
            });
            let g0;
            let g1;
            let g2;
            try {
                const i = 0;
                g0 = sparse[i];
                g1 = sparse[i + 1];
                g2 = sparse[i + 2];
            } finally {
                delete Object.prototype[1];
            }

            // String indexing and string-builder aliasing safety
            let sb = "he";
            sb += "llo";
            const i1 = 1;
            const ch = sb[i1];
            const ch2 = sb[i1 + 1];
            const suffix = "!";
            const copy = sb + suffix;
            sb += " world";

            // String key + offset must perform JS string concatenation ("1" + 1 === "11", "1" + 0 === "10")
            const map = { "1": 11, "10": 100, "11": 111 };
            const sk = "1";
            const m0 = map[sk];
            const mZero = map[sk + 0];
            const mOne = map[sk + 1];

            // BigInt through AddLocal3/SubLocal3/MulLocal3/DivLocal3
            const ba = 100n;
            const bb = 25n;
            const bSum = ba + bb;
            const bSub = ba - bb;
            const bMul = ba * bb;
            const bDiv = ba / bb;

            // Optional chaining must not be fused into GetElemLocalTo
            const nil = null;
            const opt = nil?.[i1];

            // valueOf() evaluation order on null[obj + 1] vs null[obj]
            const log = [];
            const keyObj = {
                valueOf() { log.push("v"); return 0; },
                toString() { log.push("s"); return "0"; },
            };
            try { const bad0 = nil[keyObj]; } catch (e) { log.push(e instanceof TypeError ? "T0" : "?"); }
            try { const bad1 = nil[keyObj + 1]; } catch (e) { log.push(e instanceof TypeError ? "T1" : "?"); }

            // Object with own getter + valueOf key
            const withGetter = {
                n: 5,
                get 3() { return this.n * 10; },
            };
            const kObj = { valueOf() { return 2; } };
            const gv = withGetter[kObj + 1];

            return [
                g0, g1, g2,
                ch, ch2, copy, sb,
                m0, mZero, mOne,
                bSum === 125n, bSub === 75n, bMul === 2500n, bDiv === 4n,
                opt === undefined,
                log.join(","),
                gv,
            ];
        }
        return checkSlowPaths();
        "#,
    );
    assert_eq!(
        outcome.result.unwrap(),
        json!([
            10,
            222,
            30,
            "e",
            "l",
            "hello!",
            "hello world",
            11,
            100,
            111,
            true,
            true,
            true,
            true,
            true,
            "T0,v,T1",
            50
        ])
    );

    // Site::Key error location on fused `let v = arr[k + 1];` matches unfused `return arr[k + 1];`
    // (both inline slow path and convert-frame valueOf path).
    for init_k in [
        "const k = 1n;",
        "const k = Symbol.iterator;",
        "const k = { valueOf() { return 1n; } };",
        "const k = { valueOf() { return Symbol.iterator; } };",
    ] {
        let fused = run(
            &rt,
            &format!("const arr = [1, 2]; {init_k}\nlet v = arr[k + 1]; return v;"),
        )
        .result
        .unwrap_err();
        let unfused = run(
            &rt,
            &format!("const arr = [1, 2]; {init_k}\nreturn  arr[k + 1];"),
        )
        .result
        .unwrap_err();
        assert_eq!(
            fused.location,
            unfused.location,
            "fused vs unfused error location mismatch for `{init_k}`: {} vs {}",
            fused.message_lossy(),
            unfused.message_lossy()
        );
        assert_eq!(fused.location, Some((2, 13)));
    }
}

#[test]
fn fused_linear_algebra_and_direct_arith_imm_semantics() {
    let rt = Runtime::make();

    // 1. Direct immediate arithmetic fast path (AddI/SubI/MulI/DivI) + slow path
    //    (string concat, BigInt, NaN, -0.0, valueOf) + comparison/mod ArithI & JumpUnlessI.
    let imm = run(
        &rt,
        r#"
        function immOps(x) {
            return [x + 1, x - 2, x * 3, x / 4, x % 5, x < 10 ? 1 : 0, x === 8 ? 1 : 0];
        }
        const negZero = -0;
        const a = immOps(8);
        const b = immOps("8");
        const c = [
            Object.is(negZero + 0, 0),
            Object.is(negZero - 0, -0),
            Object.is(negZero * 3, -0),
            Object.is(negZero / 4, -0),
            Number.isNaN(NaN + 1),
            Number.isNaN(NaN - 2),
            Number.isNaN(NaN * 3),
            Number.isNaN(NaN / 4),
        ];
        const log = [];
        const obj = { valueOf() { log.push("v"); return 12; } };
        const d = [obj + 3, obj - 3, obj * 3, obj / 3, log.length];
        let bigAddThrew = false;
        try { const x = 2n; void (x + 1); } catch (e) { bigAddThrew = e instanceof TypeError; }
        let bigMulThrew = false;
        try { const x = 2n; void (x * 3); } catch (e) { bigMulThrew = e instanceof TypeError; }
        return { a, b, c, d, bigAddThrew, bigMulThrew };
        "#,
    );
    assert_eq!(
        imm.result.unwrap().to_json(),
        json!({
            "a": [9, 6, 24, 2, 3, 1, 1],
            "b": ["81", 6, 24, 2, 3, 1, 0],
            "c": [true, true, true, true, true, true, true, true],
            "d": [15, 9, 36, 4, 4],
            "bigAddThrew": true,
            "bigMulThrew": true,
        })
    );

    // 2. Fused 3- and 4-local linear-algebra ops:
    //    AddMulLocals (a + b * c), MulAddLocals (a * b + c),
    //    SubMulLocals (a - b * c), MulSubLocals (a * b - c),
    //    Dot2Locals (a * b + c * d).
    //    Includes IEEE-754 non-FMA precision test, -0.0, NaN, +/-Inf, string concat,
    //    string builder aliasing, BigInt, exact JS valueOf() evaluation order, and error order.
    let linear = run(
        &rt,
        r#"
        function addMul(a, b, c) { return a + b * c; }
        function mulAdd(a, b, c) { return a * b + c; }
        function subMul(a, b, c) { return a - b * c; }
        function mulSub(a, b, c) { return a * b - c; }
        function dot2(a, b, c, d) { return a * b + c * d; }

        // Basic numeric fast path
        const basic = [
            addMul(10, 3, 4),
            mulAdd(3, 4, 10),
            subMul(10, 3, 4),
            mulSub(3, 4, 10),
            dot2(2, 3, 4, 5),
        ];

        // IEEE-754 non-FMA precision test:
        // b = 1 + 2^-27, c = 1 + 2^-27 => exact b*c = 1 + 2^-26 + 2^-54,
        // IEEE-754 double-rounded b*c = 1 + 2^-26, so -(1 + 2^-26) + (b * c) MUST be 0.0
        // (whereas FMA mul_add(b, c, a) would produce 2^-54 != 0.0).
        const p = 1 + 2 ** -27;
        const negS = -(1 + 2 ** -26);
        const one = 1;
        const nonFma = [
            Object.is(addMul(negS, p, p), 0),
            Object.is(mulAdd(p, p, negS), 0),
            Object.is(subMul(1 + 2 ** -26, p, p), 0),
            Object.is(mulSub(p, p, 1 + 2 ** -26), 0),
            Object.is(dot2(p, p, negS, one), 0),
        ];

        // Signed zeros, NaN, Inf
        const nz = -0;
        const pz = 0;
        const m1 = -1;
        const p1 = 1;
        const inf = Infinity;
        const special = [
            Object.is(addMul(nz, nz, p1), -0),
            Object.is(addMul(nz, pz, p1), 0),
            Object.is(mulAdd(pz, m1, nz), -0),
            Object.is(mulAdd(pz, m1, pz), 0),
            Object.is(subMul(nz, nz, p1), 0),
            Object.is(subMul(nz, pz, p1), -0),
            Object.is(mulSub(pz, m1, nz), 0),
            Object.is(mulSub(pz, m1, pz), -0),
            Object.is(dot2(nz, p1, nz, p1), -0),
            Object.is(dot2(nz, p1, pz, p1), 0),
            Number.isNaN(addMul(1, NaN, 2)),
            Number.isNaN(dot2(inf, 0, 1, 2)),
            addMul(inf, 2, 3) === inf,
        ];

        // Slow-path string concat order & string builder aliasing
        const strings = [
            addMul("x", 2, 3),
            mulAdd(2, 3, "x"),
            addMul("x", "2", "3"),
            mulAdd("2", "3", "x"),
        ];
        function builderAlias() {
            let s = "ab";
            s += "cd";
            const x = 2;
            const y = 3;
            const t = s + x * y;
            s += "ef";
            return [t, s];
        }

        // BigInt slow path + mixed BigInt TypeError
        const bigs = [
            String(addMul(1n, 2n, 3n)),
            String(mulAdd(2n, 3n, 1n)),
            String(subMul(10n, 2n, 3n)),
            String(mulSub(2n, 3n, 10n)),
            String(dot2(2n, 3n, 4n, 5n)),
        ];
        let mixedThrew = 0;
        for (const fn of [
            () => addMul(1n, 2, 3),
            () => mulAdd(2n, 3n, 1),
            () => subMul(1, 2n, 3n),
            () => mulSub(2n, 3n, 1),
            () => dot2(2n, 3n, 4, 5),
        ]) {
            try { fn(); } catch (e) { if (e instanceof TypeError) mixedThrew++; }
        }

        // Exact ECMA-262 valueOf() evaluation order for all 5 ops!
        function mk(log, tag, val) {
            return { valueOf() { log.push(tag); return val; } };
        }
        const logAddMul = [];
        const rAddMul = addMul(mk(logAddMul, "a", 10), mk(logAddMul, "b", 2), mk(logAddMul, "c", 3));
        const logMulAdd = [];
        const rMulAdd = mulAdd(mk(logMulAdd, "a", 2), mk(logMulAdd, "b", 3), mk(logMulAdd, "c", 10));
        const logSubMul = [];
        const rSubMul = subMul(mk(logSubMul, "a", 10), mk(logSubMul, "b", 2), mk(logSubMul, "c", 3));
        const logMulSub = [];
        const rMulSub = mulSub(mk(logMulSub, "a", 2), mk(logMulSub, "b", 3), mk(logMulSub, "c", 10));
        const logDot2 = [];
        const rDot2 = dot2(
            mk(logDot2, "a", 2),
            mk(logDot2, "b", 3),
            mk(logDot2, "c", 4),
            mk(logDot2, "d", 5),
        );

        // String-returning valueOf on AddMul vs MulAdd
        const strObj = { valueOf() { return "S"; } };
        const objStrOrder = [addMul(strObj, 2, 3), mulAdd(2, 3, strObj)];

        // Error short-circuit order: in a + (b * c), b * c throws before a.valueOf() runs.
        const errLog = [];
        let errOrderOk = false;
        try {
            addMul(mk(errLog, "a", 1), 2n, 3);
        } catch (e) {
            errOrderOk = e instanceof TypeError && errLog.length === 0;
        }

        // Staged replay checkpointing: a later valueOf() mutating an earlier operand MUST NOT
        // re-execute an already-completed multiplication.
        // Repro 1: MulAdd with native Array.prototype.toString operand mutated by c.valueOf().
        const repro1 = (() => {
            const a = 2;
            const b = [3];
            const c = { valueOf() { b.push(9); return 10; } };
            return a * b + c;
        })();

        // Repro 2: Dot2 where c.valueOf() installs a.valueOf = () => 999 on earlier operand a.
        let repro2Calls = 0;
        const repro2 = (() => {
            const a = [2];
            const b = 3;
            const c = { valueOf() { repro2Calls++; a.valueOf = () => 999; return 4; } };
            const d = 5;
            return a * b + c * d;
        })();

        // Repro 3: Dot2 where c.valueOf() deletes a.valueOf after a * b already completed.
        const repro3 = (() => {
            const a = { valueOf() { return 2; } };
            const b = 3;
            const c = { valueOf() { delete a.valueOf; return 4; } };
            const d = 5;
            return a * b + c * d;
        })();

        // Repro 4: AddMul where a.valueOf() mutates earlier operand b after b * c completed.
        const repro4 = (() => {
            const b = [2];
            const c = 3;
            const a = { valueOf() { b.push(9); return 10; } };
            return a + b * c;
        })();

        return {
            basic,
            nonFma,
            special,
            strings,
            builder: builderAlias(),
            bigs,
            mixedThrew,
            order: {
                addMul: [rAddMul, logAddMul],
                mulAdd: [rMulAdd, logMulAdd],
                subMul: [rSubMul, logSubMul],
                mulSub: [rMulSub, logMulSub],
                dot2: [rDot2, logDot2],
            },
            objStrOrder,
            errOrderOk,
            repro1,
            repro2: [repro2, repro2Calls],
            repro3,
            repro4,
        };
        "#,
    );
    assert_eq!(
        linear.result.unwrap().to_json(),
        json!({
            "basic": [22, 22, -2, 2, 26],
            "nonFma": [true, true, true, true, true],
            "special": [true, true, true, true, true, true, true, true, true, true, true, true, true],
            "strings": ["x6", "6x", "x6", "6x"],
            "builder": ["abcd6", "abcdef"],
            "bigs": ["7", "7", "4", "-4", "26"],
            "mixedThrew": 5,
            "order": {
                "addMul": [16, ["b", "c", "a"]],
                "mulAdd": [16, ["a", "b", "c"]],
                "subMul": [4, ["b", "c", "a"]],
                "mulSub": [-4, ["a", "b", "c"]],
                "dot2": [26, ["a", "b", "c", "d"]],
            },
            "objStrOrder": ["S6", "6S"],
            "errOrderOk": true,
            "repro1": 16,
            "repro2": [26, 1],
            "repro3": 26,
            "repro4": 16,
        })
    );

    // 3. Inner multiply error source location parity (fused vs unfused):
    //    Capturing `a` in a dummy arrow forces unfused bytecode on the identical line 2 expression.
    let loc_of = |code: &str| {
        let err = run(&rt, code).result.unwrap_err();
        err.location.expect("error location")
    };
    // Direct slow path: inner multiply BigInt TypeError in AddMulLocals
    assert_eq!(
        loc_of("let a = 1, b = 1n, c = 1;\nreturn a + b * c;"),
        loc_of("let a = 1, b = 1n, c = 1; (() => a);\nreturn a + b * c;"),
    );
    assert_eq!(
        loc_of("let a = 1, b = 1n, c = 1;\nreturn a + b * c;"),
        (2, 12),
    );
    // Convert-frame slow path: inner multiply BigInt TypeError with valueOf operand on `a`
    assert_eq!(
        loc_of("let a = { valueOf() { return 1; } }, b = 1n, c = 1;\nreturn a + b * c;"),
        loc_of("let a = { valueOf() { return 1; } }, b = 1n, c = 1; (() => a);\nreturn a + b * c;"),
    );
    // Convert-frame slow path: unconvertible outer `a` still reports outer `+` column (2, 8)
    assert_eq!(
        loc_of(
            "let a = Object.create(null), b = { valueOf() { return 2; } }, c = 3;\nreturn a + b * c;"
        ),
        loc_of(
            "let a = Object.create(null), b = { valueOf() { return 2; } }, c = 3; (() => a);\nreturn a + b * c;"
        ),
    );
    // Dot2Locals: right multiply BigInt TypeError reports column of `c * d` (2, 16)
    assert_eq!(
        loc_of("let a = 1, b = 2, c = 1n, d = 1;\nreturn a * b + c * d;"),
        loc_of("let a = 1, b = 2, c = 1n, d = 1; (() => a);\nreturn a * b + c * d;"),
    );
    assert_eq!(
        loc_of("let a = 1, b = 2, c = 1n, d = 1;\nreturn a * b + c * d;"),
        (2, 16),
    );
    // Outer `+` BigInt TypeError reports column of `a` (2, 8)
    assert_eq!(
        loc_of("let a = 1n, b = 2, c = 3;\nreturn a + b * c;"),
        loc_of("let a = 1n, b = 2, c = 3; (() => a);\nreturn a + b * c;"),
    );
    assert_eq!(
        loc_of("let a = 1n, b = 2, c = 3;\nreturn a + b * c;"),
        (2, 8),
    );
    // Synchronous Step::Call failure inside staged Convert frame (e.g. native Date.prototype.valueOf
    // throwing TypeError on a non-Date receiver) must also report the inner multiply column:
    assert_eq!(
        loc_of("let a = 1, b = { valueOf: Date.prototype.valueOf }, c = 2;\nreturn a + b * c;"),
        loc_of(
            "let a = 1, b = { valueOf: Date.prototype.valueOf }, c = 2; (() => a);\nreturn a + b * c;"
        ),
    );
    assert_eq!(
        loc_of("let a = 1, b = { valueOf: Date.prototype.valueOf }, c = 2;\nreturn a + b * c;"),
        (2, 12),
    );
    assert_eq!(
        loc_of(
            "let a = 1, b = 2, c = { valueOf: Date.prototype.valueOf }, d = 3;\nreturn a * b + c * d;"
        ),
        loc_of(
            "let a = 1, b = 2, c = { valueOf: Date.prototype.valueOf }, d = 3; (() => a);\nreturn a * b + c * d;"
        ),
    );
    assert_eq!(
        loc_of(
            "let a = 1, b = 2, c = { valueOf: Date.prototype.valueOf }, d = 3;\nreturn a * b + c * d;"
        ),
        (2, 16),
    );
}

#[test]
fn fused_linear_algebra_and_direct_arith_imm_suspend_and_resume() {
    use psychoscript::{RunOutcome, from_bytes, to_bytes};
    use std::sync::Condvar;
    use std::time::Duration;

    #[derive(Clone, Default)]
    struct Gate(Arc<(Mutex<(usize, usize)>, Condvar)>);
    impl Gate {
        fn mark(&self) {
            let (m, c) = &*self.0;
            m.lock().unwrap().0 += 1;
            c.notify_all();
        }
        fn wait_entered(&self, n: usize) {
            let (m, c) = &*self.0;
            let mut s = m.lock().unwrap();
            while s.0 < n {
                s = c.wait_timeout(s, Duration::from_millis(10)).unwrap().0;
            }
        }
        fn release(&self) {
            let (m, c) = &*self.0;
            m.lock().unwrap().1 += 1;
            c.notify_all();
        }
        fn held(&self) -> bool {
            let s = self.0.0.lock().unwrap();
            s.0 > s.1
        }
    }

    let make_rt = |gate: Option<Gate>| {
        Runtime::make().globals(move |_| {
            let g1 = gate.clone();
            let g2 = gate.clone();
            [
                (
                    "pause_here",
                    HostFunction::new(move |_, _| {
                        if let Some(g) = &g1 {
                            g.mark();
                        }
                        HostValue::Null
                    }),
                ),
                (
                    "held",
                    HostFunction::new(move |_, _| {
                        HostValue::Bool(g2.as_ref().is_some_and(Gate::held))
                    }),
                ),
            ]
        })
    };

    let code = r#"
        const log = [];
        function mk(tag, val, shouldPause) {
            return {
                valueOf() {
                    log.push(tag);
                    if (shouldPause) {
                        pause_here();
                        while (held()) {}
                    }
                    return val;
                }
            };
        }
        function addMul(a, b, c) { return a + b * c; }
        function mulAdd(a, b, c) { return a * b + c; }
        function subMul(a, b, c) { return a - b * c; }
        function mulSub(a, b, c) { return a * b - c; }
        function dot2(a, b, c, d) { return a * b + c * d; }
        function imm(x) { return (x + 5) * 2; }

        const r1 = addMul(mk("a1", 10, false), mk("b1", 2, true), mk("c1", 3, false));
        const r2 = mulAdd(mk("a2", 2, false), mk("b2", 3, false), mk("c2", 10, true));
        const r3 = subMul(mk("a3", 10, true), mk("b3", 2, false), mk("c3", 3, false));
        const r4 = mulSub(mk("a4", 2, true), mk("b4", 3, false), mk("c4", 10, false));
        const r5 = dot2(mk("a5", 2, false), mk("b5", 3, true), mk("c5", 4, false), mk("d5", 5, true));
        const r6 = imm(mk("x6", 7, true));
        return { r1, r2, r3, r4, r5, r6, log };
    "#;

    let opts = ProgramOptions::new().run_id("linear-suspend");

    // Step through all 7 pause points, serializing via to_bytes/from_bytes into a brand-new Runtime each time.
    let mut bytes: Option<Vec<u8>> = None;
    for _ in 0..7 {
        let gate = Gate::default();
        let rt = make_rt(Some(gate.clone()));
        let program = match &bytes {
            None => rt.program(code, &opts),
            Some(b) => rt.resume(&from_bytes(b).unwrap()).unwrap(),
        };
        let suspender = program.suspender();
        let g = gate.clone();
        let outcome = std::thread::scope(|s| {
            let handle = s.spawn(move || {
                g.wait_entered(1);
                let mut res = suspender.suspend(None);
                for _ in 0..1000 {
                    match res {
                        Err(e) if !e.running.is_empty() => {
                            std::thread::sleep(Duration::from_millis(1));
                            res = suspender.suspend(None);
                        }
                        _ => break,
                    }
                }
                g.release();
                res
            });
            let out = program.run_resumable().unwrap();
            let _ = handle.join();
            out
        });
        match outcome {
            RunOutcome::Suspended(s) => {
                bytes = Some(to_bytes(&s.state));
            }
            RunOutcome::Done(_) => panic!("expected suspend at pause point"),
        }
    }

    // Final resume in a fresh Runtime finishes the program cleanly.
    let rt = make_rt(None);
    let final_program = rt
        .resume(&from_bytes(bytes.as_ref().unwrap()).unwrap())
        .unwrap();
    let final_outcome = match final_program.run_resumable().unwrap() {
        RunOutcome::Done(done) => done,
        RunOutcome::Suspended(_) => panic!("expected completion on final resume"),
    };

    assert_eq!(
        final_outcome.result.unwrap().to_json(),
        json!({
            "r1": 16,
            "r2": 16,
            "r3": 4,
            "r4": -4,
            "r5": 26,
            "r6": 24,
            "log": [
                "b1", "c1", "a1",
                "a2", "b2", "c2",
                "b3", "c3", "a3",
                "a4", "b4", "c4",
                "a5", "b5", "c5", "d5",
                "x6"
            ]
        })
    );
}

#[test]
fn get_prop_local_semantics_getters_primitives_and_error_locations() {
    let rt = Runtime::make();

    // 1. Monomorphic & polymorphic objects, deleted properties, frozen objects, own/proto getters,
    //    and prototype getters on string/number primitives (including string builder aliasing safety).
    let outcome = run(
        &rt,
        r#"
        function readMonomorphic(objs) {
            let sum = 0;
            for (let i = 0; i < objs.length; i++) {
                const o = objs[i];
                sum += o.x + o.y;
            }
            return sum;
        }
        const mono = [];
        for (let i = 0; i < 100; i++) mono.push({ x: i, y: i * 2 });
        const monoSum = readMonomorphic(mono);

        // Exercise GetLocal2 -> GetLocal + GetPropLocal split across `i < arr.length`,
        // `sum += o.x`, `x * o.y`, `f(a, b.c)`, and UTF-16 string `.length` on locals.
        function pair(a, b) {
            return a + b;
        }
        let splitSum = 0;
        let scaledSum = 0;
        let callSum = 0;
        const scale = 3;
        for (let i = 0; i < mono.length; i++) {
            const o = mono[i];
            splitSum += o.x;
            splitSum += o.y;
            scaledSum += scale * o.y;
            callSum += pair(i, o.x);
        }
        const emoji = "a😀b";
        let strIters = 0;
        for (let i = 0; i < emoji.length; i++) strIters++;
        // Sparse array must bypass the dense .length fast path and still report exact length.
        const sparse = [];
        sparse[10] = 1;
        let sparseIters = 0;
        for (let i = 0; i < sparse.length; i++) sparseIters++;

        // Polymorphic shapes, deleted properties, and frozen objects at the same GetPropLocal site.
        function readVal(o) {
            return o.val;
        }
        const p1 = { val: 10, extra: 1 };
        const p2 = { a: 1, val: 20 };
        const p3 = Object.freeze({ a: 1, b: 2, val: 30 });
        const p4 = { pad: 0, val: 40 };
        const polyBefore = [readVal(p1), readVal(p2), readVal(p3), readVal(p4)];
        delete p4.pad;
        const afterShift = readVal(p4);
        delete p4.val;
        const afterDelete = readVal(p4) === undefined;

        // Own getter and prototype getter on local receiver.
        const proto = {};
        let protoCalls = 0;
        Object.defineProperty(proto, "g", {
            get() {
                protoCalls++;
                return this.base + 5;
            },
            configurable: true,
        });
        const child = Object.create(proto);
        child.base = 37;
        const ownGetterObj = {
            base: 100,
            get g() {
                return this.base + 1;
            },
        };
        function readG(o) {
            return o.g;
        }
        const getters = [readG(child), readG(ownGetterObj), protoCalls];

        // Prototype getter on a string primitive that captures `this` while the local string
        // is in builder mode: clearing builder=false on slow path keeps the captured string intact.
        let capturedThis = null;
        Object.defineProperty(String.prototype, "captureSelf", {
            get() {
                capturedThis = this;
                return this.length;
            },
            configurable: true,
        });
        let s = "hello";
        s += " world";
        const lenBefore = s.captureSelf;
        const lenProp = s.length;
        s += "!";
        const capturedStr = String(capturedThis);
        delete String.prototype.captureSelf;

        // Prototype getter on a number primitive.
        Object.defineProperty(Number.prototype, "doubled", {
            get() {
                return Number(this) * 2;
            },
            configurable: true,
        });
        const num = 21;
        const numDoubled = num.doubled;
        delete Number.prototype.doubled;

        // Function.length and arguments.length on locals must bypass dense Array.length fast path.
        function threeArgs(a, b, c) {
            const args = arguments;
            return [threeArgs.length, args.length];
        }
        const fnAndArgsLen = threeArgs(1, 2, 3, 4);

        return {
            monoSum,
            splitSum,
            scaledSum,
            callSum,
            strIters,
            sparseIters,
            polyBefore,
            afterShift,
            afterDelete,
            getters,
            lenBefore,
            lenProp,
            capturedStr,
            s,
            numDoubled,
            fnAndArgsLen,
        };
        "#,
    );
    assert_eq!(
        outcome.result.unwrap(),
        json!({
            "monoSum": 14850,
            "splitSum": 14850,
            "scaledSum": 29700,
            "callSum": 9900,
            "strIters": 4,
            "sparseIters": 11,
            "polyBefore": [10, 20, 30, 40],
            "afterShift": 40,
            "afterDelete": true,
            "getters": [42, 101, 1],
            "lenBefore": 11,
            "lenProp": 11,
            "capturedStr": "hello world",
            "s": "hello world!",
            "numDoubled": 42,
            "fnAndArgsLen": [3, 4],
        })
    );

    // TDZ: accessing a property of a lexical local before its declaration must stay GetLocalChk
    // and throw ReferenceError (not fuse into GetPropLocal).
    let tdz_err = run(
        &rt,
        "function f() { return x.foo; let x = { foo: 1 }; }\nreturn f();",
    )
    .result
    .unwrap_err();
    assert_eq!(tdz_err.kind, DiagnosticKind::ExecutionFailure);
    assert!(
        tdz_err.message.to_string_lossy().contains("ReferenceError"),
        "unexpected TDZ error: {}",
        tdz_err.message.to_string_lossy()
    );

    // 2. Null/undefined error message AND exact (line, col) location parity between fused
    //    GetPropLocal (`o.foo`, `o["foo"]`, `(o).foo`) and unfused GetProp (`(0, o).foo`).
    let check_err = |code: &str| {
        let err = run(&rt, code).result.unwrap_err();
        (
            err.kind,
            err.location,
            err.message.to_string_lossy().into_owned(),
        )
    };
    let fused_null = check_err("const o = null;\nreturn o.foo;");
    let paren_null = check_err("const o = null;\nreturn (o).foo;");
    let unfused_null = check_err("const o = null;\nreturn (0, o).foo;");
    assert_eq!(fused_null.0, DiagnosticKind::ExecutionFailure);
    assert_eq!(fused_null.1, Some((2, 8)));
    assert_eq!(paren_null.1, Some((2, 9)));
    assert_eq!(unfused_null.1, Some((2, 9)));
    assert!(
        fused_null
            .2
            .contains("Cannot read properties of null (reading 'foo')"),
        "unexpected fused null error: {}",
        fused_null.2
    );
    assert!(
        unfused_null
            .2
            .contains("Cannot read properties of null (reading 'foo')"),
        "unexpected unfused null error: {}",
        unfused_null.2
    );

    let fused_undef = check_err("let u;\nreturn u.bar;");
    assert_eq!(fused_undef.0, DiagnosticKind::ExecutionFailure);
    assert_eq!(fused_undef.1, Some((2, 8)));
    assert!(
        fused_undef
            .2
            .contains("Cannot read properties of undefined (reading 'bar')"),
        "unexpected fused undef error: {}",
        fused_undef.2
    );

    let fused_computed = check_err("const o = null;\nreturn o['baz'];");
    assert_eq!(fused_computed.0, DiagnosticKind::ExecutionFailure);
    assert_eq!(fused_computed.1, Some((2, 8)));
    assert!(
        fused_computed
            .2
            .contains("Cannot read properties of null (reading 'baz')"),
        "unexpected fused computed error: {}",
        fused_computed.2
    );

    // GetLocal2 -> GetLocal + GetPropLocal split preserves exact error location on `x + o.foo`.
    let split_null = check_err("const x = 1, o = null;\nreturn x + o.foo;");
    assert_eq!(split_null.0, DiagnosticKind::ExecutionFailure);
    assert_eq!(split_null.1, Some((2, 12)));
    assert!(
        split_null
            .2
            .contains("Cannot read properties of null (reading 'foo')"),
        "unexpected split null error: {}",
        split_null.2
    );

    // 3. Suspending getter invoked through GetPropLocal survives suspend -> to_bytes -> from_bytes -> resume.
    let getter_code = r#"
        const obj = {
            get heavy() {
                let acc = 0;
                for (let i = 0; i < 1_000_000; i++) {
                    acc = (acc + i) % 1_000_003;
                }
                return acc;
            },
        };
        return obj.heavy + 7;
    "#;
    let expected = run(&rt, getter_code).json().expect("baseline getter");
    let prog = rt.program(getter_code, &ProgramOptions::new());
    let suspender = prog.suspender();
    let (res, ans) = std::thread::scope(|s| {
        let h = s.spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(5));
            suspender.suspend(None)
        });
        (
            prog.run_resumable().expect("run_resumable"),
            h.join().unwrap(),
        )
    });
    match res {
        psychoscript::RunOutcome::Done(o) => {
            assert_eq!(o.json().expect("done getter"), expected);
        }
        psychoscript::RunOutcome::Suspended(s) => {
            assert!(matches!(
                ans.expect("suspend answer"),
                psychoscript::RunOutcome::Suspended(_)
            ));
            let bytes = psychoscript::to_bytes(&s.state);
            let decoded = psychoscript::from_bytes(&bytes).expect("from_bytes");
            let resumed = Runtime::make().resume(&decoded).expect("resume");
            let final_out = match resumed.run_resumable().expect("resumed getter") {
                psychoscript::RunOutcome::Done(o) => o,
                psychoscript::RunOutcome::Suspended(_) => panic!("unexpected second suspend"),
            };
            assert_eq!(final_out.json().expect("resumed result"), expected);
        }
    }
}

#[test]
fn for_loop_superinstruction_and_local_imm_to_semantics() {
    let rt = Runtime::make();
    let outcome = rt.execute(
        r#"
        const out = [];

        // Counted for-loop (< and <=), var/let, prefix/postfix ++, 0-iter, empty body.
        const n5 = 5;
        let sLt = 0;
        for (let i = 0; i < n5; i++) sLt += i;
        let sLe = 0;
        for (let i = 0; i <= n5; ++i) sLe += i;
        let zeroLt = 0;
        for (let i = 5; i < n5; i++) zeroLt++;
        let zeroLe = 0;
        for (let i = 6; i <= n5; i++) zeroLe++;
        var emptyI = 0;
        for (emptyI = 0; emptyI < n5; emptyI++) {}
        out.push(sLt, sLe, zeroLt, zeroLe, emptyI);

        // break, continue, labeled continue/break, try/finally continue.
        const n6 = 6;
        let bcSum = 0;
        let finCount = 0;
        for (let i = 0; i < n6; i++) {
            try {
                if (i === 1) continue;
                if (i === 4) break;
                bcSum += i;
            } finally {
                finCount++;
            }
        }
        let nested = 0;
        const limY = 3;
        const limX = 4;
        outer: for (let y = 0; y <= limY; y++) {
            for (let x = 0; x < limX; x++) {
                if (x === 2) continue outer;
                nested += y * 10 + x;
            }
        }
        out.push(bcSum, finCount, nested);

        // Body mutates i and limit; NaN index and NaN limit.
        let dynLim = 8;
        const seen = [];
        for (let i = 0; i < dynLim; i++) {
            seen.push(i);
            if (i === 1) i = 3;
            if (i === 4) dynLim = 6;
        }
        let nanIters = 0;
        let nanLim = 5;
        for (let i = 0; i < nanLim; i++) {
            nanIters++;
            if (i === 1) i = NaN;
        }
        let nanLimVal = NaN;
        let zeroNan = 0;
        for (let i = 0; i < nanLimVal; i++) zeroNan++;
        out.push(seen.join(","), nanIters, zeroNan);

        // Per-iteration let closure capture still isolates bindings.
        const fns = [];
        const capN = 3;
        for (let i = 0; i < capN; i++) fns.push(() => i);
        out.push(fns.map((f) => f()).join(","));

        // Non-numeric slow paths: BigInt, string limit, valueOf on limit and index.
        const bigLim = 3n;
        let bigSum = 0n;
        for (let i = 0n; i < bigLim; i++) bigSum += i;
        let bigLeSum = 0n;
        for (let i = 0n; i <= bigLim; i++) bigLeSum += i;
        const strLim = "3";
        let strCount = 0;
        for (let i = 0; i < strLim; i++) strCount++;

        let limCalls = 0;
        const objLim = { valueOf() { limCalls++; return 3; } };
        const limLog = [];
        for (let vi = 0; vi < objLim; vi++) {
            limLog.push(vi);
        }

        // Index becomes an object with valueOf() that mutates limit (which also has valueOf()).
        let bothLimVal = 2;
        const bothLim = { valueOf() { return bothLimVal; } };
        const bothSeen = [];
        for (let i = 0; i <= bothLim; i++) {
            bothSeen.push(Number(i));
            if (i === 0) {
                i = { valueOf() { bothLimVal = 4; return 2; } };
            }
        }
        out.push(Number(bigSum), Number(bigLeSum), strCount, limCalls + ":" + limLog.join(","), bothSeen.join(","));

        // const loop index still throws TypeError.
        let constLoopThrew = false;
        try {
            const cn = 2;
            for (const i = 0; i < cn; i++) {}
        } catch (e) {
            constLoopThrew = e instanceof TypeError;
        }
        out.push(constLoopThrew);

        // Local-immediate 3-operand arithmetic: init, assign, compound, aliasing, -0.0 preservation.
        const base = 10;
        const add1 = base + 5;
        const addNeg = base + (-3);
        const sub1 = base - 4;
        const subImm = 1 - base;
        const subImm255 = 255 - base;
        const mulR = base * 4;
        const mulL = 5 * base;
        const divR = base / 4;
        let alias = 20;
        alias = 1 - alias;
        alias = alias + 19;
        alias = alias - 10;
        alias = alias * 3;
        alias = alias / 5;
        let comp = 10;
        comp += 5;
        comp -= 3;
        comp *= 2;
        comp /= 4;
        out.push(add1, addNeg, sub1, subImm, subImm255, mulR, mulL, divR, alias, comp);

        // -0.0 sign preservation (must NOT conflate x - 0 with x + 0 or -0 literal with +0).
        const negZero = -0;
        const mzSub0 = negZero - 0;
        const mzAdd0 = negZero + 0;
        const mulNeg0 = base * -0;
        const divNeg0 = base / -0;
        out.push(
            Object.is(mzSub0, -0),
            Object.is(mzAdd0, 0),
            Object.is(mulNeg0, -0),
            divNeg0 === -Infinity
        );

        // Non-numeric slow paths for local-imm-to: string, BigInt error, valueOf/toPrimitive hints.
        const str5 = "5";
        const sAdd = str5 + 1;
        const sSub = str5 - 1;
        const sSubImm = 1 - str5;
        const sMul = str5 * 3;
        const sDiv = str5 / 2;
        let bigMixThrew = false;
        try {
            const b5 = 5n;
            const bad = b5 + 1;
            void bad;
        } catch (e) {
            bigMixThrew = e instanceof TypeError;
        }
        const hints = [];
        const hintObj = {
            [Symbol.toPrimitive](h) {
                hints.push(h);
                return 6;
            }
        };
        const hAdd = hintObj + 1;
        const hSub = hintObj - 1;
        const hSubImm = 10 - hintObj;
        const hMul = hintObj * 2;
        const hDiv = hintObj / 3;
        out.push(sAdd, sSub, sSubImm, sMul, sDiv, bigMixThrew, hints.join(","), hAdd, hSub, hSubImm, hMul, hDiv);

        // TDZ self-reference and const reassignment errors remain intact.
        let tdzThrew = false;
        try {
            let tdz = 1 - tdz;
            void tdz;
        } catch (e) {
            tdzThrew = e instanceof ReferenceError;
        }
        let constAssignThrew = false;
        try {
            const locked = 1;
            locked = base + 1;
        } catch (e) {
            constAssignThrew = e instanceof TypeError;
        }
        out.push(tdzThrew, constAssignThrew);

        return out;
        "#,
    );
    assert_eq!(
        outcome.result.unwrap(),
        json!([
            10,
            15,
            0,
            0,
            5,
            5,
            5,
            124,
            "0,1,4,5",
            2,
            0,
            "0,1,2",
            3,
            6,
            3,
            "4:0,1,2",
            "0,3,4",
            true,
            15,
            7,
            6,
            -9,
            245,
            40,
            50,
            2.5,
            -6,
            6,
            true,
            true,
            true,
            true,
            "51",
            4,
            -4,
            15,
            2.5,
            true,
            "default,number,number,number,number",
            7,
            5,
            4,
            12,
            2,
            true,
            true
        ])
    );

    // Comparison error inside a fused ForLoopLt (mutating limit to Symbol.iterator / unconvertible object)
    // must point at the test clause (`i < lim`), not the update clause (`i++`).
    let cmp_sym_err = rt
        .execute(
            "let lim = 3;\nfor (\n  let i = 0;\n  i < lim;\n  i++\n) {\n  if (i === 1) lim = Symbol.iterator;\n}\n",
        )
        .result
        .unwrap_err();
    assert_eq!(cmp_sym_err.location, Some((4, 3)));
    let cmp_obj_err = rt
        .execute(
            "let lim = 3;\nfor (\n  let i = 0;\n  i < lim;\n  i++\n) {\n  if (i === 1) lim = Object.create(null);\n}\n",
        )
        .result
        .unwrap_err();
    assert_eq!(cmp_obj_err.location, Some((4, 3)));

    // Update error inside a fused ForLoopLt (mutating index to Object.create(null) or
    // an unconvertible object with valueOf/toString returning objects) must still point
    // at the update clause (`i++`), not the test clause (`i < lim`).
    let upd_err = rt
        .execute(
            "const lim = 3;\nfor (\n  let i = 0;\n  i < lim;\n  i++\n) {\n  if (i === 1) i = Object.create(null);\n}\n",
        )
        .result
        .unwrap_err();
    assert_eq!(upd_err.location, Some((5, 3)));
    let upd_conv_err = rt
        .execute(
            "const lim = 3;\nfor (\n  let i = 0;\n  i < lim;\n  i++\n) {\n  if (i === 1) i = { valueOf() { return {}; }, toString() { return {}; } };\n}\n",
        )
        .result
        .unwrap_err();
    assert_eq!(upd_conv_err.location, Some((5, 3)));
    let cmp_exotic_err = rt
        .execute(
            "let lim = 3;\nfor (\n  let i = 0;\n  i < lim;\n  i++\n) {\n  if (i === 1) lim = { [Symbol.toPrimitive]: 123 };\n}\n",
        )
        .result
        .unwrap_err();
    assert_eq!(cmp_exotic_err.location, Some((4, 3)));
}

#[test]
fn for_loop_add_assign_one_fusion_and_soundness() {
    let rt = Runtime::make();
    let outcome = rt.execute(
        r#"
        const out = [];

        // Fused forms: let/var/existing local, < and <=, i += 1, i = i + 1, i = 1 + i,
        // negative/fractional/-0/multi-declarator init, 0-iter, empty body.
        const n5 = 5;
        let sLt = 0;
        for (let i = 0; i < n5; i += 1) sLt += i;
        let sLe = 0;
        for (let i = 0; i <= n5; i += 1) sLe += i;
        let sVar = 0;
        for (var vi = 0; vi < n5; vi += 1) sVar += vi;
        let sAssign = 0;
        for (let i = 0; i < n5; i = i + 1) sAssign += i;
        let sComm = 0;
        for (let i = 0; i <= n5; i = 1 + i) sComm += i;
        let existing = "before";
        let sExist = 0;
        for (existing = 0; existing < n5; existing += 1) sExist += existing;
        let sMulti = 0;
        for (let i = 0, lim = 4; i < lim; i += 1) sMulti += i;
        let sNeg = 0;
        const n2 = 2;
        for (let i = -3; i < n2; i += 1) sNeg += i;
        const fracSeen = [];
        const n3 = 3;
        for (let i = 0.5; i < n3; i += 1) fracSeen.push(i);
        const negZeroFirst = [];
        for (let i = -0; i < n2; i += 1) negZeroFirst.push(Object.is(i, -0));
        let negOneToPosZero = false;
        for (let i = -1; i < n2; i += 1) {
            if (i === 0) negOneToPosZero = Object.is(i, 0);
        }
        let zeroIter = 0;
        for (let i = 5; i < n5; i += 1) zeroIter += 1;
        out.push(
            sLt,
            sLe,
            sVar,
            vi,
            sAssign,
            sComm,
            sExist,
            existing,
            sMulti,
            sNeg,
            fracSeen.join(","),
            negZeroFirst.join(","),
            negOneToPosZero,
            zeroIter
        );

        // break, continue, labeled continue, try/finally, nested loops.
        const n6 = 6;
        let bcSum = 0;
        let finCount = 0;
        for (let i = 0; i < n6; i += 1) {
            try {
                if (i === 1) continue;
                if (i === 4) break;
                bcSum += i;
            } finally {
                finCount += 1;
            }
        }
        let nested = 0;
        const limY = 3;
        const limX = 4;
        outer: for (let y = 0; y <= limY; y += 1) {
            for (let x = 0; x < limX; x = x + 1) {
                if (x === 2) continue outer;
                nested += y * 10 + x;
            }
        }
        out.push(bcSum, finCount, nested);

        // Non-numeric / dynamic limits (NaN, string, BigInt, valueOf, mutated limit).
        const nanLim = NaN;
        let nanCount = 0;
        for (let i = 0; i < nanLim; i += 1) nanCount += 1;
        const strLim = "3";
        let strCount = 0;
        for (let i = 0; i < strLim; i += 1) strCount += 1;
        const bigLim = 3n;
        let bigCmpCount = 0;
        for (let i = 0; i < bigLim; i += 1) bigCmpCount += 1;
        let limCalls = 0;
        const objLim = { valueOf() { limCalls += 1; return 3; } };
        const objSeen = [];
        for (let i = 0; i < objLim; i += 1) objSeen.push(i);
        let dynLim = 6;
        let dynCount = 0;
        for (let i = 0; i < dynLim; i += 1) {
            dynCount += 1;
            if (i === 2) dynLim = 4;
        }
        out.push(nanCount, strCount, bigCmpCount, limCalls + ":" + objSeen.join(","), dynCount);

        // Soundness non-fusion cases: must follow JS `+ 1` semantics, NOT `++`.
        // 1. String init: concatenates instead of incrementing numerically.
        const strInitSeen = [];
        const strBound = "0111";
        for (let i = "0"; i.length < strBound.length; i += 1) strInitSeen.push(i);
        const strLexSeen = [];
        const strLexLim = "1";
        for (let i = "0"; i < strLexLim; i += 1) {
            strLexSeen.push(i);
            if (strLexSeen.length === 3) break;
        }
        // 2. BigInt init: `0n += 1` and `0n + 1` must throw TypeError.
        let bigInitAddAssignThrew = false;
        try {
            const bl = 3n;
            for (let i = 0n; i < bl; i += 1) {}
        } catch (e) {
            bigInitAddAssignThrew = e instanceof TypeError;
        }
        let bigInitAssignThrew = false;
        try {
            const bl = 3n;
            for (let i = 0n; i < bl; i = i + 1) {}
        } catch (e) {
            bigInitAssignThrew = e instanceof TypeError;
        }
        // 3. Body reassigns i to string -> `"x" + 1 === "x1"` (not NaN).
        let afterStrMut = null;
        for (let i = 0; i < n3; i += 1) {
            if (i === 1) i = "x";
            afterStrMut = i;
        }
        var varStrMut;
        for (varStrMut = 0; varStrMut < n3; varStrMut += 1) {
            if (varStrMut === 1) varStrMut = "x";
        }
        // 4. Body reassigns i to BigInt -> must throw TypeError.
        let bodyBigThrew = false;
        try {
            for (let i = 0; i < n3; i += 1) {
                if (i === 1) i = 1n;
            }
        } catch (e) {
            bodyBigThrew = e instanceof TypeError;
        }
        // 5. Body reassigns i via object with ToPrimitive default vs number hint.
        const hints = [];
        for (let i = 0; i < n3; i += 1) {
            if (i === 0) {
                i = {
                    [Symbol.toPrimitive](hint) {
                        hints.push(hint);
                        return 1;
                    }
                };
            }
        }
        // 6. Write to i in subsequent declarator of f.init blocks fusion.
        const initWriteSeen = [];
        for (let i = 0, _ = (i = "a"); i.length < n3; i += 1) initWriteSeen.push(i);
        var initVarWrite;
        for (var initVarWrite = 0, _ = (initVarWrite = "a"); initVarWrite < "b"; initVarWrite += 1) {
            if (initVarWrite.length === 3) break;
        }
        // 7. Write to i in f.test blocks fusion.
        const testWriteSeen = [];
        for (let i = 0; (i = "a"), i.length < n3; i += 1) {
            testWriteSeen.push(i);
            break;
        }
        // 8. Captured per-iteration let blocks fusion and isolates closures.
        const fns = [];
        for (let i = 0; i < n3; i += 1) fns.push(() => i);
        // 9. Step != 1 blocks fusion.
        const step2 = [];
        for (let i = 0; i < n6; i += 2) step2.push(i);
        // 10. Destructuring / logical-assign / for-of writes in f.body block fusion.
        var destrArr;
        for (destrArr = 0; destrArr < n3; destrArr += 1) {
            if (destrArr === 1) [destrArr] = ["z"];
        }
        var destrObj;
        for (destrObj = 0; destrObj < n3; destrObj += 1) {
            if (destrObj === 1) ({ destrObj } = { destrObj: "z" });
        }
        var logOr;
        for (logOr = 0; logOr < n3; logOr += 1) {
            logOr ||= "z";
        }
        var forOfWrite;
        for (forOfWrite = 0; forOfWrite < n3; forOfWrite += 1) {
            if (forOfWrite === 1) for (forOfWrite of ["z"]) {}
        }
        // 11. `var` redeclaration inside f.body or f.init blocks fusion.
        for (var redeclBody = 0; redeclBody < n3; redeclBody += 1) {
            if (redeclBody === 1) {
                var redeclBody = "z";
            }
        }
        for (hoistBody = 0; hoistBody < n3; hoistBody += 1) {
            if (hoistBody === 1) {
                var hoistBody = "z";
            }
        }
        for (var redeclInit = 0, redeclInit = "a"; redeclInit < "b"; redeclInit += 1) {
            if (redeclInit.length === 3) break;
        }
        // 12. const index still throws TypeError.
        let constThrew = false;
        try {
            for (const i = 0; i < n2; i += 1) {}
        } catch (e) {
            constThrew = e instanceof TypeError;
        }
        // 13. Outer i already incremented when comparison throws on Symbol limit.
        var afterCmpErr = -1;
        try {
            let lim = 3;
            for (afterCmpErr = 0; afterCmpErr < lim; afterCmpErr += 1) {
                if (afterCmpErr === 1) lim = Symbol.iterator;
            }
        } catch (e) {}

        out.push(
            strInitSeen.join(","),
            strLexSeen.join(","),
            bigInitAddAssignThrew,
            bigInitAssignThrew,
            afterStrMut,
            varStrMut,
            bodyBigThrew,
            hints.join(","),
            initWriteSeen.join(","),
            initVarWrite,
            testWriteSeen.join(","),
            fns.map((f) => f()).join(","),
            step2.join(","),
            destrArr,
            destrObj,
            logOr,
            forOfWrite,
            redeclBody,
            hoistBody,
            redeclInit,
            constThrew,
            afterCmpErr
        );
        return out;
        "#,
    );
    assert_eq!(
        outcome.result.unwrap(),
        json!([
            10,
            15,
            10,
            5,
            10,
            15,
            10,
            5,
            6,
            -5,
            "0.5,1.5,2.5",
            "true,false",
            true,
            0,
            5,
            5,
            124,
            0,
            3,
            3,
            "4:0,1,2",
            4,
            "0,01,011",
            "0,01,011",
            true,
            true,
            "x",
            "x1",
            true,
            "default",
            "a,a1",
            "a11",
            "a",
            "0,1,2",
            "0,2,4",
            "z1",
            "z1",
            "z1",
            "z1",
            "z1",
            "z1",
            "a11",
            true,
            2
        ])
    );

    // Comparison error inside a fused `i += 1` / `i = i + 1` loop must point at `i < lim`.
    for upd in ["i += 1", "i = i + 1", "i = 1 + i"] {
        let src = format!(
            "let lim = 3;\nfor (\n  let i = 0;\n  i < lim;\n  {upd}\n) {{\n  if (i === 1) lim = Symbol.iterator;\n}}\n"
        );
        let err = rt.execute(&src).result.unwrap_err();
        assert_eq!(err.location, Some((4, 3)), "update form: {upd}");
    }
}

// The cycle check skips its walk for an object nothing holds, so whatever puts a value inside an array, an arguments
// object, a plain object or an error has to say so: storing that container back into the value is still refused,
// as the reference refuses it. Each value below reaches its container without having been inside one before.
#[test]
fn a_cycle_is_refused_however_the_value_got_inside_its_container() {
    let rt = Runtime::make().globals(|_| {
        [
            (
                "give",
                HostFunction::new(|_, _| {
                    let inner = HostValue::object([("n", HostValue::Number(1.0))]);
                    HostValue::object([
                        ("inner", inner),
                        ("list", HostValue::array([HostValue::array([])])),
                    ])
                }),
            ),
            (
                "write",
                HostFunction::direct(|ctx, args| {
                    let (o, k, v) = (args.get(0), args.get(1), args.get(2));
                    match k.as_f64() {
                        Some(i) => ctx.set_index(o, i as u32, v)?,
                        None => ctx.set(o, "x", v)?,
                    }
                    Ok(Val::undefined())
                }),
            ),
            (
                "pack",
                HostFunction::direct(|ctx, args| Ok(ctx.array(&[args.get(0)]))),
            ),
            (
                "append",
                HostFunction::direct(|ctx, args| {
                    ctx.array_push(args.get(0), args.get(1))?;
                    Ok(Val::undefined())
                }),
            ),
        ]
    });
    let outcome = run(
        &rt,
        r#"const from = (x) => { const s = new Set(); s.add(x); return s }
        const makers = {
            "literal field": (x) => ({ x }),
            "computed field": (x) => ({ ["k" + 1]: x }),
            "class field": (x) => new (class { f = x })(),
            "member write": (x) => { const o = {}; o.x = x; return o },
            "array literal": (x) => [x],
            "array literal after a spread": (x) => [...[], x],
            "index write": (x) => { const a = []; a[0] = x; return a },
            "index write past the end": (x) => { const a = []; a[3] = x; return a },
            "sparse index write": (x) => { const a = []; a[4000000000] = x; return a },
            "push": (x) => { const a = []; a.push(x); return a },
            "unshift": (x) => { const a = []; a.unshift(x); return a },
            "splice": (x) => { const a = [0]; a.splice(0, 1, x); return a },
            "fill": (x) => [0].fill(x),
            "with": (x) => [0].with(0, x),
            "toSpliced": (x) => [0].toSpliced(0, 1, x),
            "concat": (x) => [].concat(x),
            "Array.of": (x) => Array.of(x),
            "map": (x) => [0].map(() => x),
            "flatMap": (x) => [0].flatMap(() => x),
            "Array.from an iterable": (x) => Array.from(from(x)),
            "Array.from with a mapper": (x) => Array.from([0], () => x),
            "Array.from an array-like": (x) => Array.from({ length: 1 }, () => x),
            "array spread": (x) => [...from(x)],
            "array rest pattern": (x) => { const [...r] = from(x); return r },
            "iterator toArray": (x) => from(x).values().toArray(),
            "iterator result": (x) => from(x).values().next(),
            "generator result": (x) => (function* () { yield x })().next(),
            "arguments": (x) => (function () { return arguments })(x),
            "arguments write": (x) => (function () { arguments[0] = x; return arguments })(0),
            "rest parameter": (x) => ((...r) => r)(x),
            "Object.groupBy": (x) => Object.groupBy(from(x), () => "k"),
            "Map.groupBy": (x) => Map.groupBy(from(x), () => "k").get("k"),
            "AggregateError": (x) => new AggregateError(from(x)),
            "JSON.parse reviver": (x) => JSON.parse('{"a":1}', (k, v) => (k === "a" ? x : v)),
            "Promise.all": (x) => Promise.all(from(x)),
            "Promise.allSettled": (x) => Promise.allSettled(from(x)),
            "direct host write": (x) => { const o = {}; write(o, "x", x); return o },
            "direct host index write": (x) => { const a = []; write(a, 0, x); return a },
            "direct host array": (x) => pack(x),
            "direct host push": (x) => { const a = []; append(a, x); return a },
        }
        const accepted = []
        const refused = (name, store) => {
            try { store(); accepted.push(name) } catch (e) { if (!e.message.includes("circular")) accepted.push(name + ": " + e.message) }
        }
        for (const [name, make] of Object.entries(makers)) {
            const x = {}
            const made = await make(x)
            refused(name, () => (x.back = made))
        }
        const object = give(), array = give()
        refused("a host object's field", () => (object.inner.back = object))
        refused("a host array's item", () => array.list[0].push(array))
        ;((strings) => refused("a template's raw strings", () => strings.raw.push(strings)))`a`
        refused("a lazy built-in's method", () => (Symbol.prototype[Symbol.toPrimitive].self = Symbol.prototype))
        return accepted"#,
    );
    assert_eq!(outcome.result.unwrap(), json!([]));
}

/// An object's keys, in the order the data has them.
fn keys(d: &Data) -> Vec<String> {
    match d {
        Data::Object(fields) => fields
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect(),
        _ => Vec::new(),
    }
}

#[test]
fn results_and_host_values_keep_the_programs_key_order() {
    // Every way a result crosses (the flat fast path, the fast walk, the walk a promise needs, an error), and a host
    // call's arguments, keep insertion order with or without `preserve-order`.
    let rt = Runtime::make();
    let result = |code: &str| run(&rt, code).result.unwrap();
    assert_eq!(keys(&result("return { b: 1, a: 2 }")), ["b", "a"]);
    let nested = result("return { z: { y: 1, x: 2 }, m: [], c: 1, b: 2, a: 3 }");
    assert_eq!(keys(&nested), ["z", "m", "c", "b", "a"]);
    let Data::Object(fields) = &nested else {
        unreachable!()
    };
    assert_eq!(keys(&fields[0].1), ["y", "x"]);
    assert_eq!(
        keys(&result("return { b: Promise.resolve(1), a: 2 }")),
        ["b", "a"]
    );
    let err = result("const e = new Error('m'); e.name = 'Custom'; e.z = 1; e.a = 2; return e");
    assert_eq!(keys(&err), ["name", "message", "z", "a"]);
    assert_eq!(err.get("name"), Some(&Data::from("Custom")));
    let dup = Data::Object(vec![("a".into(), Data::Null), ("a".into(), Data::Null)]);
    assert_ne!(dup, json!({ "a": null, "b": 1 }));
    let big_dup = Data::Object(
        (0..16)
            .map(|i| (format!("k{i}").into(), Data::Null))
            .chain([("k0".into(), Data::Null)])
            .collect(),
    );
    let mut big_map = serde_json::Map::new();
    for i in 0..17 {
        big_map.insert(format!("k{i}"), serde_json::Value::Null);
    }
    assert_ne!(big_dup, serde_json::Value::Object(big_map));
    let (rt, seen) = echo();
    let back = run(&rt, "return Object.keys(echo({ b: 1, a: 2 }))")
        .result
        .unwrap();
    assert_eq!(back, json!(["b", "a"]));
    let seen = seen.lock().unwrap()[0].clone();
    let HostValue::Object(fields) = seen else {
        panic!("{seen:?}")
    };
    assert_eq!(
        fields
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        ["b", "a"]
    );
}

#[test]
fn const_folding_preserves_tdz_reference_errors() {
    let rt = Runtime::make();
    let cases = [
        (
            "direct hoisted call",
            "f(); const X = 96; function f() { return X; }",
        ),
        (
            "registered arrow before decl",
            "let f; function reg(g) { f = g; } reg(() => X); f(); const X = 96;",
        ),
        (
            "iife calling hoisted fn",
            "const a = (() => f())(); const X = 96; function f() { return X; }",
        ),
        (
            "nested transitive hoisted call",
            "function outer() { const a = callF(); const X = 96; function f() { return X; } function callF() { return f(); } } outer();",
        ),
        (
            "multi-hop hoisted chain",
            "g(); const X = 96; function g() { return h(); } function h() { return f(); } function f() { return X; }",
        ),
        (
            "mutual recursion entered before decl",
            "b(true); const X = 96; function a() { return b(false); } function b(go) { return go ? a() : X; }",
        ),
        (
            "arrow inside early hoisted fn",
            "f(); const X = 96; function f() { const g = () => X; return g(); }",
        ),
        ("typeof in tdz", "typeof X; const X = 1;"),
        ("self-referential const", "const X = X + 1;"),
        ("forward const reference", "const Y = X + 1; const X = 1;"),
        ("multi-declarator forward ref", "const Y = X, X = 1;"),
        (
            "switch hoisted call before const",
            "switch (0) { case 0: f(); case 1: const X = 1; function f() { return X; } }",
        ),
        (
            "switch skipped const case",
            "switch (1) { case 0: const X = 1; break; case 1: return (() => X)(); }",
        ),
        (
            "parameter default calls hoisted fn",
            "function outer(a = f()) { const X = 96; function f() { return X; } } outer();",
        ),
        (
            "generator yields hoisted fn before const",
            "function* g() { yield f; const X = 96; function f() { return X; } } const fn = g().next().value; fn();",
        ),
        (
            "redeclared hoisted fn",
            "function f() { return 0; } f(); const X = 96; function f() { return X; }",
        ),
        (
            "finally block tdz",
            "try {} finally { const Y = X + 1; const X = 1; }",
        ),
        (
            "for loop closure created before const",
            "for (let i = 0; i < 2; i++) { const g = () => K; g(); const K = 10; }",
        ),
        (
            "class ctor closure before const",
            "let saved; class C { constructor() { saved = () => X; } } new C(); saved(); const X = 96;",
        ),
        (
            "shadowed inner const tdz",
            "const X = 1; { const Y = X; const X = 2; }",
        ),
        (
            "shadowed inner const tdz via hoisted fn",
            "const X = 1; { f(); const X = 2; function f() { return X; } }",
        ),
        ("compound assign in tdz", "X += 1; const X = 96;"),
        ("unary op in tdz", "return -X; const X = 96;"),
    ];
    for (label, code) in cases {
        let err = run(&rt, code)
            .result
            .expect_err(&format!("{label}: expected ReferenceError"));
        let msg = err.message.to_string_lossy();
        assert!(
            msg.contains("ReferenceError"),
            "{label}: expected ReferenceError, got {}: {msg}",
            err.kind
        );
    }

    // Sloppy-mode Annex B block function escaping a throwing try block before `const X` initializes.
    let err = run(
        &rt,
        "function boom() { throw new Error('boom'); } try { boom(); const X = 1; function f() { return X; } } catch (e) {} f();",
    )
    .result
    .expect_err("sloppy try-escape must throw ReferenceError");
    assert!(
        err.message.to_string_lossy().contains("ReferenceError"),
        "expected ReferenceError, got {}",
        err.message.to_string_lossy()
    );
}

#[test]
fn const_folding_preserves_const_assignment_and_typeof() {
    let rt = Runtime::make();
    for code in [
        "const X = 96; X = 1;",
        "const X = 96; X += 1;",
        "const X = 96; X++;",
        "const X = 96; const f = () => { X = 1; }; f();",
        "const X = 1; X &&= 2;",
    ] {
        let err = run(&rt, code)
            .result
            .expect_err(&format!("{code}: expected TypeError"));
        assert!(
            err.message.to_string_lossy().contains("TypeError"),
            "{code}: got {}",
            err.message.to_string_lossy()
        );
    }
    // Logical assignment short-circuits before storing.
    assert_eq!(
        run(&rt, "const X = 0; X &&= 2; return X;").result.unwrap(),
        json!(0)
    );
    // `typeof` initialized primitive constants.
    assert_eq!(
        run(
            &rt,
            "const N = 1, B = true, Z = null, U = undefined; return [typeof N, typeof B, typeof Z, typeof U];",
        )
        .result
        .unwrap(),
        json!(["number", "boolean", "object", "undefined"])
    );
    // Diagnostic keeps identifier name when calling a folded constant.
    let err = run(&rt, "const X = 96; X();").result.unwrap_err();
    assert!(
        err.message
            .to_string_lossy()
            .contains("X is not a function"),
        "got {}",
        err.message.to_string_lossy()
    );
}

#[test]
fn const_folding_ieee754_and_bitwise_exact() {
    let rt = Runtime::make();
    let res = run(
        &rt,
        r#"
        const Z = 0;
        const NZ = -0;
        const NZ2 = -(0);
        const INF = 1 / 0;
        const NINF = -1 / 0;
        const NAN = 0 / 0;
        const A = 96;
        const B = A * 2;
        const C = B - 2;
        const M1 = 96, M2 = M1 * 2, M3 = M2 - 2;
        const FX = 1.0000000000000002;
        const FY = 1.0000000000000002;
        const FZ = -1.0;
        const MIN_I32 = -2147483648;
        let dynZero = 0;
        let fmaDynX = FX;
        return [
            Object.is(NZ, -0),
            Object.is(NZ2, -0),
            Object.is(-NZ, 0),
            Object.is(+NZ, -0),
            Object.is(-Z, -0),
            Object.is(Z * -1, -0),
            Object.is(-0 + -0, -0),
            Object.is(-0 + 0, 0),
            Object.is(-0 % 2, -0),
            1 / NZ === -Infinity,
            INF === Infinity,
            NINF === -Infinity,
            Number.isNaN(NAN),
            NAN === NAN,
            NAN !== NAN,
            NAN < 1,
            NAN <= 1,
            NAN > 1,
            NAN >= 1,
            -0 === 0,
            -0 < 0,
            -0 <= 0,
            !NAN,
            !NZ,
            !0,
            !1,
            !null,
            !undefined,
            !true,
            !false,
            0.1 + 0.2 === 0.30000000000000004,
            FX * FY + FZ === fmaDynX * FY + FZ,
            ~0 === -1,
            ~(-1) === 0,
            ~(0 / 0) === -1,
            (0xff000000 >>> 0) === 4278190080,
            (-1 >>> 0) === 4294967295,
            (-8 >> 1) === -4,
            (1 << 31) === -2147483648,
            (0b1010 & 0b1100) === 0b1000,
            (0b1010 | 0b1100) === 0b1110,
            (0b1010 ^ 0b1100) === 0b0110,
            (17 % 5) === 2,
            (-17 % 5) === -2,
            Number.isNaN(1 % 0),
            A === 96 && B === 192 && C === 190,
            M1 === 96 && M2 === 192 && M3 === 190,
            dynZero + MIN_I32 === -2147483648,
            dynZero < MIN_I32,
        ];
        "#,
    )
    .result
    .unwrap();
    let expected = vec![
        true, true, true, true, true, true, true, true, true, true, true, true, true, false, true,
        false, false, false, false, true, false, true, true, true, true, false, true, true, false,
        true, true, true, true, true, true, true, true, true, true, true, true, true, true, true,
        true, true, true, true, false,
    ];
    assert_eq!(res, json!(expected));
}

#[test]
fn const_folding_scopes_modules_and_depth_caps() {
    let rt = Runtime::make();
    // Module-style CJS pattern with impure statement between consts, hoisted factory, and object method.
    let mod_src = r#"
        "use strict";
        const SIM_W = 96;
        const SQRT = Math.sqrt;
        const SIM_H = 60;
        const CELLS = SIM_W * SIM_H;
        const NAN = 0 / 0;
        const NZ = -0;
        const INF = 1 / 0;
        function make() {
            const cells = CELLS * 2;
            const buf = new Float32Array(256);
            buf[2 + SIM_W * 2] = 42;
            return {
                paint() {
                    const a = buf;
                    const base = 2;
                    const v = a[base + SIM_W * 2];
                    a[base + SIM_W * 2] = SIM_W;
                    return [SIM_W * 2 + SIM_H + SQRT(0), cells, v, a[194], Number.isNaN(NAN), Object.is(NZ, -0), INF === Infinity];
                },
            };
        }
        return [make().paint(), make.toString().includes("SIM_W")];
    "#;
    let compiled = rt.compile_module(mod_src, "fold_mod.js").unwrap();
    let bytes = compiled.to_bytes();
    let decoded = psychoscript::CompiledModule::from_bytes(&bytes).unwrap();
    let (mut sess, init) = rt.session("null;", &ProgramOptions::new());
    init.result.unwrap();
    let out = sess.eval_compiled(&decoded).result.unwrap();
    assert_eq!(out, json!([[252, 11520, 42, 96, true, true, true], true]));

    // Non-const `let` must not fold.
    assert_eq!(
        run(&rt, "let X = 1; const f = () => X; X = 2; return f();")
            .result
            .unwrap(),
        json!(2)
    );

    // Shadowed inner `const` / `let` and shadowed `undefined`.
    assert_eq!(
        run(
            &rt,
            r#"
            const X = 1;
            let innerConst, innerLet;
            { const X = 2; innerConst = (() => X)(); }
            { let X = 3; innerLet = (() => X)(); }
            function shadowUndef(undefined) { return undefined; }
            const blockUndef = (() => { const undefined = 7; return undefined; })();
            return [X, innerConst, innerLet, shadowUndef(42), blockUndef];
            "#,
        )
        .result
        .unwrap(),
        json!([1, 2, 3, 42, 7])
    );

    // Per-iteration loop block closure captured after `const K`.
    assert_eq!(
        run(
            &rt,
            r#"
            let saved;
            const out = [];
            for (let i = 0; i < 2; i++) {
                if (i === 1) out.push(saved());
                const K = 10;
                function h() { return K; }
                saved = h;
            }
            out.push(saved());
            return out;
            "#,
        )
        .result
        .unwrap(),
        json!([10, 10])
    );

    // 500-deep constant chain compiles cleanly without stack overflow.
    let mut chain = String::from("const c0 = 1;\n");
    for i in 1..=500 {
        chain.push_str(&format!("const c{i} = c{} + 1;\n", i - 1));
    }
    chain.push_str("return c500;");
    assert_eq!(run(&rt, &chain).result.unwrap(), json!(501));

    // Nested expression deeper than MAX_CONST_FOLD_DEPTH (64) compiles and evaluates accurately.
    let mut deep = String::from("return ");
    for _ in 0..120 {
        deep.push('(');
    }
    deep.push('1');
    for _ in 0..120 {
        deep.push_str(" + 1)");
    }
    deep.push(';');
    assert_eq!(run(&rt, &deep).result.unwrap(), json!(121));
}

#[test]
fn string_char_code_at_fast_path_and_method_ic_match_ecma262() {
    let rt = Runtime::make();
    let code = r#"
        const checks = [];
        const ok = (name, cond) => { if (!cond) checks.push(name); };
        const throwsType = (name, fn) => {
            try { fn(); checks.push(name + ": no throw"); }
            catch (e) { if (!(e instanceof TypeError)) checks.push(name + ": " + e); }
        };

        // ASCII, empty string, multi-byte UTF-8, surrogate pairs, lone surrogates
        ok("ascii", "ABC".charCodeAt(0) === 65 && "ABC".charCodeAt(1) === 66 && "ABC".charCodeAt(2) === 67);
        ok("empty", Number.isNaN("".charCodeAt(0)) && Number.isNaN("".charCodeAt()));
        ok("latin1", "é".charCodeAt(0) === 0xe9 && Number.isNaN("é".charCodeAt(1)));
        ok("surrogate pair", "😀".charCodeAt(0) === 0xd83d && "😀".charCodeAt(1) === 0xde00 && Number.isNaN("😀".charCodeAt(2)));
        const lone = "a\uD800\uDFFFb";
        ok("lone surrogates",
            lone.charCodeAt(0) === 97 &&
            lone.charCodeAt(1) === 0xd800 &&
            lone.charCodeAt(2) === 0xdfff &&
            lone.charCodeAt(3) === 98 &&
            Number.isNaN(lone.charCodeAt(4)));

        // ToIntegerOrInfinity edge cases (repeated so method IC is warmed)
        const s = "xyz";
        for (let k = 0; k < 4; k++) {
            ok("argc0", s.charCodeAt() === 120);
            ok("undef", s.charCodeAt(undefined) === 120);
            ok("+0/-0", s.charCodeAt(0) === 120 && s.charCodeAt(-0) === 120);
            ok("NaN", s.charCodeAt(NaN) === 120);
            ok("-0.5 -> 0", s.charCodeAt(-0.5) === 120);
            ok("-0.9999 -> 0", s.charCodeAt(-0.9999999999999999) === 120);
            ok("0.9 -> 0", s.charCodeAt(0.9) === 120);
            ok("1.9 -> 1", s.charCodeAt(1.9) === 121);
            ok("-1", Number.isNaN(s.charCodeAt(-1)));
            ok("-1.5", Number.isNaN(s.charCodeAt(-1.5)));
            ok("+Inf/-Inf", Number.isNaN(s.charCodeAt(Infinity)) && Number.isNaN(s.charCodeAt(-Infinity)));
            ok("large", Number.isNaN(s.charCodeAt(2147483647)) && Number.isNaN(s.charCodeAt(2147483648)) && Number.isNaN(s.charCodeAt(2 ** 40)) && Number.isNaN(s.charCodeAt(2 ** 64)));
            ok("oob", Number.isNaN(s.charCodeAt(3)) && Number.isNaN(s.charCodeAt(999)));
        }

        // Non-numeric indices and argc >= 2 fallback
        let side = 0;
        const box = { valueOf() { side++; return 2; } };
        ok("str idx", s.charCodeAt("1") === 121);
        ok("null/bool idx", s.charCodeAt(null) === 120 && s.charCodeAt(false) === 120 && s.charCodeAt(true) === 121);
        ok("valueOf idx", s.charCodeAt(box) === 122 && side === 1);
        ok("argc2 num", s.charCodeAt(1, 999) === 121);
        ok("argc2 valueOf", s.charCodeAt(box, "ignored") === 122 && side === 2);
        throwsType("symbol idx", () => s.charCodeAt(Symbol.iterator));
        throwsType("bigint idx", () => s.charCodeAt(1n));

        // Non-string receivers via .call
        const cca = String.prototype.charCodeAt;
        ok("call num", cca.call(123, 0) === 49 && cca.call(123, 2) === 51 && cca.call(123) === 49);
        ok("call obj", cca.call({ toString() { return "pq"; } }, 1) === 113);
        throwsType("call null", () => cca.call(null, 0));
        throwsType("call undef", () => cca.call(undefined, 0));
        throwsType("call null argc0", () => cca.call(null));

        // Own primitive properties (`length` and index) never bypassed by String.prototype IC
        throwsType("str.length()", () => "abc".length());
        String.prototype.length = () => 42;
        try {
            throwsType("str.length() shadowed", () => "abc".length());
        } finally {
            delete String.prototype.length;
        }
        throwsType("str[0]()", () => "abc"[0]());

        // Polymorphic GetMethod site (string <-> object)
        const poly = (x) => x.charCodeAt(0);
        const custom = { charCodeAt(i) { return 900 + i; } };
        ok("poly", poly("A") === 65 && poly(custom) === 900 && poly("B") === 66 && poly(custom) === 900);

        // Getter on String.prototype (receives primitive string `this` in strict mode)
        let getterThis = null;
        Object.defineProperty(String.prototype, "__testFoo", {
            configurable: true,
            get() {
                "use strict";
                getterThis = typeof this + ":" + this;
                return function(n) { return this.charCodeAt(n) + 1; };
            },
        });
        try {
            const callFoo = (v) => v.__testFoo(1);
            ok("proto getter 1", callFoo("ab") === 99 && getterThis === "string:ab");
            getterThis = null;
            ok("proto getter 2", callFoo("cd") === 101 && getterThis === "string:cd");
        } finally {
            delete String.prototype.__testFoo;
        }

        // Overriding and deleting String.prototype.charCodeAt reflect immediately
        const callCca = (v, i) => v.charCodeAt(i);
        ok("before override", callCca("ab", 0) === 97 && callCca("ab", 1) === 98);
        String.prototype.charCodeAt = function(i) { return 1000 + i; };
        try {
            ok("after override", callCca("ab", 0) === 1000 && callCca("ab", 1) === 1001);
            delete String.prototype.charCodeAt;
            throwsType("after delete", () => callCca("ab", 0));
        } finally {
            String.prototype.charCodeAt = cca;
        }
        ok("after restore", callCca("ab", 0) === 97);

        return checks;
    "#;
    assert_eq!(run(&rt, code).result.unwrap(), json!([]));

    // Snapshot round-trip through to_bytes / from_bytes on a fresh Runtime preserves charCodeAt.
    let (mut sess, started) = rt.session(
        r#"
            const s = "Aé😀\uD800";
            const cca = String.prototype.charCodeAt;
            return {
                read(idx) {
                    return [
                        s.charCodeAt(),
                        s.charCodeAt(undefined),
                        s.charCodeAt(-0.5),
                        s.charCodeAt(idx),
                        s.charCodeAt(2),
                        s.charCodeAt(3),
                        s.charCodeAt(4),
                        Number.isNaN(s.charCodeAt(-1)),
                        Number.isNaN(s.charCodeAt(99)),
                        s.charCodeAt(NaN),
                        cca.call(123, 1),
                    ];
                },
            };
        "#,
        &ProgramOptions::new(),
    );
    assert_eq!(started.result.unwrap(), json!(null));
    let expected = json!([65, 65, 65, 0xe9, 0xd83d, 0xde00, 0xd800, true, true, 65, 50]);
    assert_eq!(
        sess.call("read", &[Data::from(json!(1))]).result.unwrap(),
        expected
    );
    let bytes = to_bytes(&sess.save().expect("save"));
    let restored = from_bytes(&bytes).expect("from_bytes");
    let fresh = Runtime::make();
    let mut again = fresh.restore_session(&restored).expect("restore_session");
    assert_eq!(
        again.call("read", &[Data::from(json!(1))]).result.unwrap(),
        expected
    );
}

#[test]
fn logical_keep_jumps_preserve_exact_values_and_short_circuit() {
    let rt = Runtime::make();
    let code = r#"
        const checks = [];
        const ok = (name, cond) => { if (!cond) checks.push(name); };

        let hits = 0;
        const rhs = (v) => { hits++; return v; };
        const obj = { k: 1 };
        const sym = Symbol.iterator;

        // Truthy values: `&&` pops and evaluates RHS; `||` keeps LHS and skips RHS
        const truthy = [true, 1, -1, Infinity, "x", 1n, sym, obj];
        for (const v of truthy) {
            const h0 = hits;
            ok("and truthy " + String(v), (v && rhs("R")) === "R" && hits === h0 + 1);
            ok("or truthy " + String(v), Object.is(v || rhs("R"), v) && hits === h0 + 1);
        }

        // Falsy values: `&&` keeps exact LHS (including -0 and NaN) and skips RHS; `||` evaluates RHS
        const falsy = [false, 0, -0, NaN, "", null, undefined, 0n];
        for (const v of falsy) {
            const h0 = hits;
            ok("and falsy " + String(v), Object.is(v && rhs("R"), v) && hits === h0);
            ok("or falsy " + String(v), (v || rhs("R")) === "R" && hits === h0 + 1);
        }

        // Chained boolean range checks (common parser/base64 pattern)
        const classify = (c) =>
            (c >= 65 && c <= 90) ? 1 :
            (c >= 97 && c <= 122) ? 2 :
            (c === 43 || c === 47) ? 3 : 0;
        ok("chain", classify(64) === 0 && classify(65) === 1 && classify(90) === 1 &&
            classify(97) === 2 && classify(122) === 2 && classify(43) === 3 &&
            classify(47) === 3 && classify(48) === 0);

        // Chained undefined / boolean fallback
        ok("undef chain", (undefined && rhs(1)) === undefined && (undefined || false || "ok") === "ok");
        ok("neg zero kept", Object.is(0 || -0, -0) && Object.is(true && -0, -0));

        return checks;
    "#;
    assert_eq!(run(&rt, code).result.unwrap(), json!([]));
}

#[test]
fn template_literal_tag_errors_preserve_hint_and_location_across_modes() {
    use psychoscript::CompiledModule;

    let expected = r"A template literal is not a function (an unescaped backtick closed the template; write \` for a literal backtick).";
    let expected_chained = r"The result of a tagged template is not a function (an unescaped backtick may have closed the template; write \` for a literal backtick).";

    let rt = Runtime::make();

    // Direct run: multiline points at the second backtick's line & column.
    let multiline = "const s = `line 1\nline 2 ``x`` line 3`\nreturn s";
    let err = run(&rt, multiline).result.unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::ExecutionFailure);
    assert_eq!(err.location, Some((2, 9)));
    assert_eq!(
        err.message.to_string_lossy(),
        format!("TypeError: {expected}\n    at <program>:2:9")
    );

    // Chained tagged template (e.g. String.raw with doubled backticks).
    let raw = "return String.raw`a ``b`` c`";
    let err = run(&rt, raw).result.unwrap_err();
    assert_eq!(err.location, Some((1, 22)));
    assert_eq!(
        err.message.to_string_lossy(),
        format!("TypeError: {expected_chained}\n    at <program>:1:22")
    );

    // TypeScript mode unwraps type assertions on the tag.
    let err = rt
        .execute_with(
            "return (`a` as any)`b`",
            &ProgramOptions::new().typescript(true),
        )
        .result
        .unwrap_err();
    assert_eq!(err.location, Some((1, 20)));
    assert_eq!(
        err.message.to_string_lossy(),
        format!("TypeError: {expected}\n    at <program>:1:20")
    );

    // CompiledModule bytes round-trip preserves both marker and quasi site.
    let mod_bytes = rt
        .compile_module(multiline, "tpl_err.js")
        .expect("compile_module")
        .to_bytes();
    let restored = CompiledModule::from_bytes(&mod_bytes).expect("from_bytes");
    let mod_rt = Runtime::make().globals(move |_| {
        let m = restored.clone();
        vec![(
            "runMod",
            HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&m))),
        )]
    });
    let err = run(&mod_rt, "return runMod()").result.unwrap_err();
    assert_eq!(err.location, Some((2, 9)));
    let msg = err.message.to_string_lossy();
    assert!(msg.starts_with(&format!("TypeError: {expected}\n")));
    assert!(msg.contains("tpl_err.js:2:9"));

    // Session save/restore preserves the marker and quasi site across serialization.
    let session_code = "return { bad() {\nconst s = `line 1\nline 2 ``x`` line 3`\nreturn s\n} }";
    let (sess, _) = rt.session(session_code, &ProgramOptions::new());
    let saved = to_bytes(&sess.save().expect("save"));
    let mut restored_sess = rt
        .restore_session(&from_bytes(&saved).expect("from_bytes"))
        .expect("restore_session");
    let err = restored_sess.call("bad", &[]).result.unwrap_err();
    assert_eq!(err.location, Some((3, 9)));
    assert_eq!(
        err.message.to_string_lossy(),
        format!("TypeError: {expected}\n    at bad (<program>:3:9)")
    );
}
