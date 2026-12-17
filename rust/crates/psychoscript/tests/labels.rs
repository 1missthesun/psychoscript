//! Value labels (Rust only, the `labels` feature, `Runtime::labels`): propagation, the control-flow hook, and
//! snapshots.
#![cfg(all(feature = "labels", feature = "compiler"))]
#![expect(clippy::unwrap_used, reason = "tests")]

use std::sync::{Arc, Mutex};

use psychoscript::{
    Decision, DecisionKind, Derivation, Derived, Failure, HostFunction, HostValue, Label, Labels,
    Runtime, Verdict,
};

#[path = "labels/probes.rs"]
mod probes;

type Seen = Arc<Mutex<Vec<(DecisionKind, Vec<String>, Option<(u32, u32)>)>>>;
type Sunk = Arc<Mutex<Vec<HostValue>>>;

fn labels(names: &[&str]) -> Labels {
    Labels::new(names.iter().copied())
}

/// A runtime whose `secret(name)` returns the text `name` labeled `secret:name`, `pending(name)` an empty string
/// labeled `pending:name`, `known(name, value)` the value labeled `from:name`, and `sink(x)` keeps what it got. The hook
/// records each decision and refuses those on a label in `refuse`.
fn runtime(refuse: &'static [&'static str]) -> (Runtime, Seen, Sunk) {
    let seen: Seen = Arc::default();
    let sunk: Sunk = Arc::default();
    let (s, k) = (seen.clone(), sunk.clone());
    let rt = Runtime::make()
        .labels(move |d: &Decision<'_>| {
            let names: Vec<String> = d.labels.iter().map(|l| l.as_str().to_owned()).collect();
            s.lock().unwrap().push((d.kind, names.clone(), d.location));
            if names
                .iter()
                .any(|n| refuse.iter().any(|r| n.starts_with(r)))
            {
                return Err(Failure::new(
                    "LabelCut",
                    format!("{:?} on {}", d.kind, names.join(",")),
                ));
            }
            Ok(Verdict::Allow)
        })
        .globals(move |_| {
            let k = k.clone();
            [
                (
                    "secret",
                    HostValue::from(HostFunction::new(|args, _| {
                        let name = args[0].as_str().unwrap_or("").to_owned();
                        HostValue::from(name.clone()).labeled(labels(&[&format!("secret:{name}")]))
                    })),
                ),
                (
                    "pending",
                    HostValue::from(HostFunction::new(|args, _| {
                        let name = args[0].as_str().unwrap_or("").to_owned();
                        HostValue::from("").labeled(labels(&[&format!("pending:{name}")]))
                    })),
                ),
                (
                    "known",
                    HostValue::from(HostFunction::new(|args, _| {
                        let name = args[0].as_str().unwrap_or("").to_owned();
                        args.get(1)
                            .cloned()
                            .unwrap_or_default()
                            .labeled(labels(&[&format!("from:{name}")]))
                    })),
                ),
                (
                    "sink",
                    HostValue::from(HostFunction::new(move |args, _| {
                        k.lock()
                            .unwrap()
                            .push(args.into_iter().next().unwrap_or_default());
                        HostValue::Undefined
                    })),
                ),
            ]
        });
    (rt, seen, sunk)
}

fn names(l: &Labels) -> Vec<&str> {
    l.iter().map(Label::as_str).collect()
}

#[test]
fn concat_and_templates_carry_labels() {
    let (rt, seen, sunk) = runtime(&[]);
    let out = rt.execute(
        r#"
        const k = secret("a")
        sink("x" + k)
        sink(`pre-${k}-post`)
        sink(`${k}`)
        sink(k + 1)
        sink("plain")
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    let sunk = sunk.lock().unwrap();
    assert_eq!(names(&sunk[0].all_labels()), ["secret:a"]);
    assert_eq!(sunk[0].unlabeled().as_str(), Some("xa"));
    assert_eq!(sunk[1].unlabeled().as_str(), Some("pre-a-post"));
    assert_eq!(names(&sunk[1].all_labels()), ["secret:a"]);
    assert_eq!(names(&sunk[2].all_labels()), ["secret:a"]);
    assert_eq!(sunk[3].unlabeled().as_str(), Some("a1"));
    assert!(sunk[4].all_labels().is_empty());
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn branches_ask_the_hook() {
    let (rt, seen, _) = runtime(&["pending:"]);
    let out = rt.execute(
        r#"
        const p = pending("bucket.arn")
        let n = 0
        try { if (p) n = 1 } catch (e) { n = String(e.message) }
        return n
        "#,
    );
    let v = out.json().unwrap();
    assert_eq!(v, serde_json::json!("Branch on pending:bucket.arn"));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, DecisionKind::Branch);
    assert_eq!(seen[0].2, Some((4, 15)));
}

/// Runs `code` and returns what `sink` got: each value's text as JSON (labels off) and its labels, with the hook's
/// decisions (kind and labels).
/// What `sink` got (each value as JSON, labels off, and its labels), the decisions, and the run's result.
type Sinks = (
    Vec<(serde_json::Value, Vec<String>)>,
    Vec<(DecisionKind, Vec<String>)>,
    Result<serde_json::Value, String>,
);

fn sinks(refuse: &'static [&'static str], code: &str) -> Sinks {
    let (rt, seen, sunk) = runtime(refuse);
    let out = rt.execute(code);
    let result = out
        .json()
        .map_err(|d| format!("{:?}: {}", d.kind, d.message));
    let sunk = sunk
        .lock()
        .unwrap()
        .iter()
        .map(|v| {
            let labels = v
                .all_labels()
                .iter()
                .map(|l| l.as_str().to_owned())
                .collect();
            let plain = v.clone().declassify(|_| true);
            (plain.to_json().unwrap_or(serde_json::Value::Null), labels)
        })
        .collect();
    let seen = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(k, l, _)| (*k, l.clone()))
        .collect();
    (sunk, seen, result)
}

/// Like `runtime`, with `lab(x)` labeling its argument in place (`from:lab`), so a function or class value can be
/// labeled.
fn lab_runtime(refuse: &'static [&'static str]) -> (Runtime, Seen, Sunk) {
    let seen: Seen = Arc::default();
    let sunk: Sunk = Arc::default();
    let (s, k) = (seen.clone(), sunk.clone());
    let rt = Runtime::make()
        .labels(move |d: &Decision<'_>| {
            let names: Vec<String> = d.labels.iter().map(|l| l.as_str().to_owned()).collect();
            s.lock().unwrap().push((d.kind, names.clone(), d.location));
            if names
                .iter()
                .any(|n| refuse.iter().any(|r| n.starts_with(r)))
            {
                return Err(Failure::new(
                    "LabelCut",
                    format!("{:?} on {}", d.kind, names.join(",")),
                ));
            }
            Ok(Verdict::Allow)
        })
        .globals(move |_| {
            let k = k.clone();
            [
                (
                    "known",
                    HostValue::from(HostFunction::new(|args, _| {
                        let name = args[0].as_str().unwrap_or("").to_owned();
                        args.get(1)
                            .cloned()
                            .unwrap_or_default()
                            .labeled(labels(&[&format!("from:{name}")]))
                    })),
                ),
                (
                    "lab",
                    HostValue::from(HostFunction::direct(|ctx, args| {
                        let v = args.get(0);
                        Ok(ctx.label(v, &labels(&["from:lab"])))
                    })),
                ),
                (
                    "sink",
                    HostValue::from(HostFunction::new(move |args, _| {
                        k.lock()
                            .unwrap()
                            .push(args.into_iter().next().unwrap_or_default());
                        HostValue::Undefined
                    })),
                ),
            ]
        });
    (rt, seen, sunk)
}

fn lab_sinks(refuse: &'static [&'static str], code: &str) -> Sinks {
    let (rt, seen, sunk) = lab_runtime(refuse);
    let out = rt.execute(code);
    let result = out
        .json()
        .map_err(|d| format!("{:?}: {}", d.kind, d.message));
    let sunk = sunk
        .lock()
        .unwrap()
        .iter()
        .map(|v| {
            let labels = v
                .all_labels()
                .iter()
                .map(|l| l.as_str().to_owned())
                .collect();
            let plain = v.clone().declassify(|_| true);
            (plain.to_json().unwrap_or(serde_json::Value::Null), labels)
        })
        .collect();
    let seen = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(k, l, _)| (*k, l.clone()))
        .collect();
    (sunk, seen, result)
}

fn one(code: &str) -> (serde_json::Value, Vec<String>) {
    let (sunk, seen, result) = sinks(&[], code);
    assert!(result.is_ok(), "{result:?}");
    assert!(seen.is_empty(), "unexpected decisions {seen:?}");
    assert_eq!(sunk.len(), 1, "{sunk:?}");
    sunk.into_iter().next().unwrap()
}

use serde_json::json;

#[test]
fn arithmetic_and_comparisons_are_labeled() {
    assert_eq!(
        one(r#"sink(known("n", 2) * 3 + 1)"#),
        (json!(7), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("n", 2) > 1)"#),
        (json!(true), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("n", 2) === 2)"#),
        (json!(true), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("n", 2) !== known("m", 2))"#),
        (json!(false), vec!["from:m".to_owned(), "from:n".to_owned()])
    );
    assert_eq!(
        one(r#"const x = known("n", 5); let y = x; y++; sink(y)"#),
        (json!(6), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(-known("n", 5))"#),
        (json!(-5), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(!known("n", 0))"#),
        (json!(true), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(typeof known("n", 0))"#),
        (json!("number"), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("n", 6) % 4)"#),
        (json!(2), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("n", 6) | 1)"#),
        (json!(7), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("n", "a") == "a")"#),
        (json!(true), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("n", 2) ** 3)"#),
        (json!(8), vec!["from:n".to_owned()])
    );
}

#[test]
fn members_carry_the_labels_of_what_they_are_read_through() {
    assert_eq!(
        one(r#"sink(known("r", { a: { b: 1 } }).a.b)"#),
        (json!(1), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("r", "abc").length)"#),
        (json!(3), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("r", [1, 2]).length)"#),
        (json!(2), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("r", [1, 2])[1])"#),
        (json!(2), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"const r = known("r", { a: 1 }); sink(r["a"])"#),
        (json!(1), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("r", { a: 1 }).missing)"#),
        (json!(null), vec!["from:r".to_owned()])
    );
}

#[test]
fn json_and_conversions_carry_labels() {
    assert_eq!(
        one(r#"sink(JSON.stringify({ x: secret("a"), y: 1 }))"#),
        (json!("{\"x\":\"a\",\"y\":1}"), vec!["secret:a".to_owned()])
    );
    assert_eq!(
        one(r#"sink(JSON.parse(known("j", '{"a":[1,2]}')).a[1])"#),
        (json!(2), vec!["from:j".to_owned()])
    );
    assert_eq!(
        one(r#"sink(String(known("n", 5)))"#),
        (json!("5"), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(Number(known("n", "5")))"#),
        (json!(5), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(parseInt(known("n", "42px")))"#),
        (json!(42), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(Math.max(known("n", 5), 9))"#),
        (json!(9), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(JSON.stringify([1, [secret("b")]]))"#),
        (json!("[1,[\"b\"]]"), vec!["secret:b".to_owned()])
    );
}

#[test]
fn string_methods_carry_labels() {
    assert_eq!(
        one(r#"sink(secret("abc").toUpperCase())"#),
        (json!("ABC"), vec!["secret:abc".to_owned()])
    );
    assert_eq!(
        one(r#"sink(secret("abc").slice(1))"#),
        (json!("bc"), vec!["secret:abc".to_owned()])
    );
    assert_eq!(
        one(r#"sink(secret("a,b").split(",")[1])"#),
        (json!("b"), vec!["secret:a,b".to_owned()])
    );
    assert_eq!(
        one(r#"sink(secret("abc").startsWith("a"))"#),
        (json!(true), vec!["secret:abc".to_owned()])
    );
    assert_eq!(
        one(r#"sink("xabc".includes(secret("abc")))"#),
        (json!(true), vec!["secret:abc".to_owned()])
    );
    assert_eq!(
        one(r#"sink(secret("abc").replace("b", "B"))"#),
        (json!("aBc"), vec!["secret:abc".to_owned()])
    );
    assert_eq!(
        one(r#"sink(secret("abc").padStart(5, "-"))"#),
        (json!("--abc"), vec!["secret:abc".to_owned()])
    );
}

#[test]
fn arrays_spread_and_destructuring_carry_labels() {
    assert_eq!(
        one(r#"sink([secret("a"), "b"].join("-"))"#),
        (json!("a-b"), vec!["secret:a".to_owned()])
    );
    assert_eq!(
        one(r#"sink([1, secret("a")].includes("a"))"#),
        (json!(true), vec!["secret:a".to_owned()])
    );
    assert_eq!(
        one(r#"sink([1, secret("a")].indexOf("a"))"#),
        (json!(1), vec!["secret:a".to_owned()])
    );
    assert_eq!(
        one(r#"sink({ ...known("r", { a: 1 }) }.a)"#),
        (json!(1), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"const { a } = known("r", { a: 1 }); sink(a)"#),
        (json!(1), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"const [x, y] = known("r", [1, 2]); sink(y)"#),
        (json!(2), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"const { a, ...rest } = known("r", { a: 1, b: 2 }); sink(rest.b)"#),
        (json!(2), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("r", [3, 4]).slice(1)[0])"#),
        (json!(4), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"sink(Object.keys(known("r", { a: 1, b: 2 })).length)"#),
        (json!(2), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"const a = [1]; a.push(secret("x")); sink(a[1])"#),
        (json!("x"), vec!["secret:x".to_owned()])
    );
}

#[test]
fn a_host_function_gets_labels_wherever_they_are() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"sink({ a: secret("a"), list: [pending("p"), 1], n: 2 })"#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert!(seen.is_empty());
    assert_eq!(sunk[0].0, json!({ "a": "a", "list": ["", 1], "n": 2 }));
    assert_eq!(sunk[0].1, ["pending:p", "secret:a"]);
}

#[test]
fn control_flow_on_labeled_values_asks_the_hook() {
    let cases: &[(&str, DecisionKind)] = &[
        ("if (k) {}", DecisionKind::Branch),
        ("k ? 1 : 2", DecisionKind::Branch),
        ("k && 1", DecisionKind::Logical),
        ("k || 1", DecisionKind::Logical),
        ("k ?? 1", DecisionKind::Nullish),
        ("k?.length", DecisionKind::Nullish),
        ("while (k) { break }", DecisionKind::Branch),
        ("for (; k;) { break }", DecisionKind::Branch),
        ("do {} while (k)", DecisionKind::Branch),
        ("switch (k) { case 'a': break }", DecisionKind::Branch),
        ("if (k === 'a') {}", DecisionKind::Branch),
        ("if (k.length > 1) {}", DecisionKind::Branch),
        ("for (const c of k) {}", DecisionKind::Iterate),
        (
            "for (const c in known('o', { a: 1 })) {}",
            DecisionKind::Iterate,
        ),
        ("const o = {}; o[k] = 1", DecisionKind::Key),
        ("const o = {}; o[k]", DecisionKind::Key),
        ("new Map().get(k)", DecisionKind::MapKey),
        ("new Set().add(k)", DecisionKind::MapKey),
        ("known('f', 1); (k ? 1 : 2)", DecisionKind::Branch),
        ("throw k", DecisionKind::Throw),
        ("[k, 'b'].sort()", DecisionKind::Sort),
        (
            "[1, 2].sort((a, b) => known('n', a - b))",
            DecisionKind::Sort,
        ),
        (
            "const o = known('o', {}); o.f = (x) => x; o.f(1)",
            DecisionKind::Callee,
        ),
        ("[...known('l', [1, 2])]", DecisionKind::Iterate),
        (
            "const [a, ...rest] = known('l', [1, 2, 3])",
            DecisionKind::Iterate,
        ),
        ("const o = {}; delete o[k]", DecisionKind::Key),
        ("({ [k]: 1 })", DecisionKind::Key),
        (
            "for (const [a, b] of known('m', [[1, 2]])) {}",
            DecisionKind::Iterate,
        ),
        ("Math.max(...known('l', [1, 2]))", DecisionKind::Iterate),
        ("known('a', [1, 2]).map(x => x)", DecisionKind::Iterate),
        (
            "for (let i = 0; i < k.length; i++) {}",
            DecisionKind::Branch,
        ),
        (
            "const f = (a = 1) => a; f(known('u', undefined))",
            DecisionKind::Nullish,
        ),
    ];
    for (code, kind) in cases {
        let program = format!(
            "const k = secret('a'); try {{ {code} }} catch (e) {{ return String(e.message) }}"
        );
        let (_, seen, result) = sinks(&["secret:", "from:"], &program);
        assert!(!seen.is_empty(), "{code}: no decision, {result:?}");
        assert_eq!(seen[0].0, *kind, "{code}: {seen:?}");
        let message = result.unwrap();
        assert!(
            message.as_str().unwrap().contains(&format!("{kind:?}")),
            "{code}: {message}"
        );
    }
}

#[test]
fn an_allowed_decision_goes_on_with_the_value() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"
        const k = known("n", 3)
        let n = 0
        if (k > 2) n += 1
        for (const x of known("l", [1, 2])) n += x
        sink(n)
        return k ? "yes" : "no"
        "#,
    );
    assert_eq!(result.unwrap(), json!("yes"));
    assert_eq!(sunk[0].0, json!(4));
    let kinds: Vec<DecisionKind> = seen.iter().map(|s| s.0).collect();
    assert_eq!(
        kinds,
        [
            DecisionKind::Branch,
            DecisionKind::Iterate,
            DecisionKind::Branch
        ]
    );
}

#[test]
fn an_uncaught_refusal_fails_the_run_with_its_kind() {
    let (rt, _, _) = runtime(&["pending:"]);
    let out = rt.execute("const p = pending('x')\nif (p) {}\nreturn 1");
    let e = out.result.unwrap_err();
    assert_eq!(e.kind.name(), "LabelCut");
    assert!(
        e.message.to_string().contains("Branch on pending:x"),
        "{}",
        e.message
    );
}

#[test]
fn a_builtin_without_label_semantics_asks_the_hook() {
    let (_, seen, result) = sinks(
        &[],
        r#"sink(Object.defineProperty({}, "a", known("r", { value: 1 })))"#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(seen[0].0, DecisionKind::Builtin);
    let (_, seen, _) = sinks(&[], r#"console.log({ a: secret("x") })"#);
    assert_eq!(seen[0].0, DecisionKind::Builtin);
}

#[test]
fn a_runtime_without_labels_refuses_a_labeled_host_value() {
    let rt = Runtime::make().globals(|_| {
        [(
            "secret",
            HostValue::from(HostFunction::new(|_, _| {
                HostValue::from("x").labeled(labels(&["secret"]))
            })),
        )]
    });
    let out = rt.execute("return secret()");
    let e = out.result.unwrap_err();
    assert!(e.message.to_string().contains("labels"), "{}", e.message);
}

#[test]
fn the_result_crosses_without_labels_once_allowed() {
    let (rt, seen, _) = runtime(&[]);
    let out = rt.execute(r#"return { a: secret("x") }"#);
    assert_eq!(out.json().unwrap(), json!({ "a": "x" }));
    assert_eq!(seen.lock().unwrap()[0].0, DecisionKind::Result);
    let (rt, _, _) = runtime(&["secret:"]);
    let out = rt.execute(r#"return { a: secret("x") }"#);
    assert_eq!(out.result.unwrap_err().kind.name(), "LabelCut");
}

/// `tick()`: an idempotent asynchronous call, pending until `open`, then 1.
#[derive(Clone, Default)]
struct Tick(Arc<Mutex<(bool, usize, Option<std::task::Waker>)>>);

impl Tick {
    fn function(&self) -> HostValue {
        let t = self.clone();
        HostValue::from(
            HostFunction::new_async(move |_, _| {
                let t = t.clone();
                t.0.lock().unwrap().1 += 1;
                std::future::poll_fn(move |cx| {
                    let mut s = t.0.lock().unwrap();
                    if s.0 {
                        return std::task::Poll::Ready(Ok(HostValue::from(1.0)));
                    }
                    s.2 = Some(cx.waker().clone());
                    std::task::Poll::Pending
                })
            })
            .idempotent(),
        )
    }

    fn calls(&self) -> usize {
        self.0.lock().unwrap().1
    }

    fn open(&self) {
        let mut s = self.0.lock().unwrap();
        s.0 = true;
        if let Some(w) = s.2.take() {
            w.wake();
        }
    }
}

fn suspending_runtime(tick: &Tick, sunk: &Sunk, seen: &Seen) -> Runtime {
    let (s, k, tick) = (seen.clone(), sunk.clone(), tick.clone());
    Runtime::make()
        .labels(move |d: &Decision<'_>| {
            let names: Vec<String> = d.labels.iter().map(|l| l.as_str().to_owned()).collect();
            s.lock().unwrap().push((d.kind, names, d.location));
            Ok(Verdict::Allow)
        })
        .globals(move |_| {
            let k = k.clone();
            [
                (
                    "secret",
                    HostValue::from(HostFunction::new(|args, _| {
                        let name = args[0].as_str().unwrap_or("").to_owned();
                        HostValue::from(name.clone()).labeled(labels(&[&format!("secret:{name}")]))
                    })),
                ),
                (
                    "sink",
                    HostValue::from(HostFunction::new(move |args, _| {
                        k.lock()
                            .unwrap()
                            .push(args.into_iter().next().unwrap_or_default());
                        HostValue::Undefined
                    })),
                ),
                ("tick", tick.function()),
            ]
        })
}

#[test]
fn labels_survive_a_suspend_and_resume_from_bytes() {
    let code = r#"
        const s = secret("a")
        const t = `x-${s}`
        const o = { s, list: [s, 2] }
        const n = await tick()
        sink(t)
        sink(o)
        sink(o.list[0] + n)
        if (s) sink("branched")
        return 1
    "#;
    let tick = Tick::default();
    let (sunk, seen): (Sunk, Seen) = Default::default();
    let rt = suspending_runtime(&tick, &sunk, &seen);
    let program = rt.program(code, &psychoscript::ProgramOptions::new());
    let suspender = program.suspender();
    let outcome = std::thread::scope(|scope| {
        let t = tick.clone();
        let h = scope.spawn(move || {
            while t.calls() == 0 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            loop {
                match suspender.suspend(None) {
                    Err(e) if !e.running.is_empty() => {
                        std::thread::sleep(std::time::Duration::from_millis(1))
                    }
                    r => return r,
                }
            }
        });
        let outcome = program.run_resumable().unwrap();
        h.join().unwrap().unwrap();
        outcome
    });
    let psychoscript::RunOutcome::Suspended(s) = outcome else {
        panic!("expected a suspended run");
    };
    assert!(sunk.lock().unwrap().is_empty());
    let bytes = psychoscript::to_bytes(&s.state);
    // A runtime without labels can't resume a state that has them.
    let plain = Runtime::make().globals(move |_| {
        [
            ("secret", HostValue::Undefined),
            ("sink", HostValue::Undefined),
            ("tick", HostValue::Undefined),
        ]
    });
    assert!(plain.resume_bytes(&bytes).is_err());
    tick.open();
    let fresh = suspending_runtime(&tick, &sunk, &seen);
    let out = match fresh.resume_bytes(&bytes).unwrap().run_resumable().unwrap() {
        psychoscript::RunOutcome::Done(o) => o,
        psychoscript::RunOutcome::Suspended(_) => panic!("expected an ended run"),
    };
    assert_eq!(out.json().unwrap(), json!(1));
    let sunk = sunk.lock().unwrap();
    assert_eq!(sunk[0].unlabeled().as_str(), Some("x-a"));
    assert_eq!(names(&sunk[0].all_labels()), ["secret:a"]);
    assert_eq!(names(&sunk[1].all_labels()), ["secret:a"]);
    assert_eq!(sunk[2].unlabeled().as_str(), Some("a1"));
    assert_eq!(names(&sunk[2].all_labels()), ["secret:a"]);
    assert_eq!(sunk[3].as_str(), Some("branched"));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.last().unwrap().0, DecisionKind::Branch);
    assert_eq!(seen.last().unwrap().2, Some((9, 9)));
}

#[test]
fn an_allowed_spread_labels_each_element() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"sink([0, ...known("r", [1, 2])][2]); sink(Math.max(...known("r", [1, 5])))"#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(sunk[0], (json!(2), vec!["from:r".to_owned()]));
    assert_eq!(sunk[1], (json!(5), vec!["from:r".to_owned()]));
    assert!(
        seen.iter().all(|s| s.0 == DecisionKind::Iterate),
        "{seen:?}"
    );
}

#[test]
fn a_decision_in_a_named_module_names_it() {
    type Sites = Arc<Mutex<Vec<(Option<String>, Option<(u32, u32)>)>>>;
    let sites: Sites = Arc::default();
    let s = sites.clone();
    let rt = Runtime::make()
        .labels(move |d: &Decision<'_>| {
            s.lock()
                .unwrap()
                .push((d.module.map(str::to_owned), d.location));
            Ok(Verdict::Allow)
        })
        .globals(|_| {
            [
                (
                    "known",
                    HostFunction::new(|_, _| HostValue::from(1.0).labeled(labels(&["from:m"]))),
                ),
                (
                    "load",
                    HostFunction::direct(|ctx, _| ctx.eval_module("\n  if (known()) {}", "lib.js")),
                ),
            ]
        });
    let out = rt.execute("load()\nif (known()) {}");
    assert!(out.result.is_ok(), "{:?}", out.result);
    assert_eq!(
        *sites.lock().unwrap(),
        [
            (Some("lib.js".to_owned()), Some((2, 3))),
            (None, Some((2, 1)))
        ]
    );
}

#[test]
fn a_direct_function_reads_a_labeled_value_as_the_value() {
    let rt = Runtime::make()
        .labels(|_: &Decision<'_>| Ok(Verdict::Allow))
        .globals(|_| {
            [
                (
                    "known",
                    HostFunction::new(|args, _| {
                        args.into_iter()
                            .next()
                            .unwrap_or_default()
                            .labeled(labels(&["from:k"]))
                    }),
                ),
                (
                    "look",
                    HostFunction::direct(|ctx, args| {
                        let (s, o, a) = (args.get(0), args.get(1), args.get(2));
                        let text = ctx.text(s).map(|t| t.into_owned()).unwrap_or_default();
                        let member = ctx.get(o, "x")?;
                        let element = ctx.get_index(a, 1)?;
                        let mut own = Vec::new();
                        ctx.for_each_own(o, |_, v| {
                            own.push(v);
                            Ok(())
                        })?;
                        let keys = ctx.keys(o).len();
                        let labeled = |v| ctx.labels(v).is_some();
                        let described = format!(
                            "{text} {} {} {} {keys} {} {}",
                            labeled(member),
                            labeled(element),
                            ctx.is_array(a),
                            own.iter().all(|v| labeled(*v)),
                            labeled(ctx.unlabel(s)),
                        );
                        Ok(ctx.string(&described))
                    }),
                ),
            ]
        });
    let out = rt.execute(r#"return look(known("text"), known({ x: 1, y: 2 }), known([1, 2]))"#);
    assert_eq!(
        out.json().unwrap(),
        serde_json::json!("text true true true 2 true false")
    );
}

#[test]
fn built_ins_take_their_label_classes_with_the_runs_first_labeled_value() {
    // Until a labeled value exists the built-ins run as with labels off; after it, the same built-in labels its
    // result, and so does one that was running when the first labeled value was made (`map` here).
    assert_eq!(
        one(r#""a".toUpperCase(); sink(secret("b").toUpperCase())"#),
        (json!("B"), vec!["secret:b".to_owned()])
    );
    assert_eq!(
        one(r#"sink([1, 2].map((x) => secret("a") + x).join("-"))"#),
        (json!("a1-a2"), vec!["secret:a".to_owned()])
    );
}

#[test]
fn a_take_verdict_answers_a_branch_and_abort_ends_the_run() {
    let take = Runtime::make()
        .labels(|d: &Decision<'_>| {
            Ok(match d.kind {
                DecisionKind::Branch => Verdict::Take(true),
                _ => Verdict::Allow,
            })
        })
        .globals(|_| {
            [(
                "pending",
                HostValue::from(HostFunction::new(|_, _| {
                    HostValue::from("").labeled(labels(&["pending:x"]))
                })),
            )]
        });
    // The empty string is falsy: the hook's answer decides the branch.
    let out = take.execute(r#"const p = pending(); return p ? "then" : "else""#);
    assert_eq!(out.json().unwrap(), json!("then"));
    // Not a branch, so its answer is no answer: the value decides.
    let out = take.execute(r#"const p = pending(); return [p].length"#);
    assert_eq!(out.json().unwrap(), json!(1));
    let abort = Runtime::make()
        .labels(|_: &Decision<'_>| Ok(Verdict::Abort(Failure::new("PlanCut", "cut here"))))
        .globals(|_| {
            [(
                "pending",
                HostValue::from(HostFunction::new(|_, _| {
                    HostValue::from("").labeled(labels(&["pending:x"]))
                })),
            )]
        });
    // No handler takes it.
    let out = abort.execute(
        r#"const p = pending(); try { if (p) return 1 } catch (e) { return "caught" } finally { return "finally" }"#,
    );
    let e = out.result.unwrap_err();
    assert_eq!(e.kind.name(), "PlanCut");
    assert!(e.message.to_string().contains("cut here"), "{}", e.message);
}

#[test]
fn a_labeled_value_makes_no_cycle() {
    for code in [
        "const o = {}; const w = known('w', {}); w.x = o; try { o.self = w.x; return 'stored' } catch (e) { return e.message }",
        "const o = {}; const w = known('w', {}); w.x = o; const c = {}; c.a = w.x; try { o.b = c; return 'stored' } catch (e) { return e.message }",
        "const a = []; const w = known('w', {}); w.x = a; try { a.push(w.x); return 'stored' } catch (e) { return e.message }",
        "const a = []; const w = known('w', {}); w.x = a; try { a[0] = w.x; return 'stored' } catch (e) { return e.message }",
        "const a = [1]; const w = known('w', {}); w.x = a; try { a[0] = w.x; return 'stored' } catch (e) { return e.message }",
        "const o = { p: 1 }; const w = known('w', {}); w.x = o; try { o.p = w.x; return 'stored' } catch (e) { return e.message }",
        "const o = {}; const w = known('w', {}); w.x = o; try { Object.defineProperty(o, 'q', { value: w.x }); return 'stored' } catch (e) { return e.message }",
        "const o = {}; const w = known('w', {}); w.x = o; const arr = [w.x]; try { o.arr = arr; return 'stored' } catch (e) { return e.message }",
    ] {
        let (rt, _, _) = runtime(&[]);
        let out = rt.execute(code);
        let message = out.json().unwrap();
        assert!(
            message.as_str().unwrap().contains("circular"),
            "{code}: {message}"
        );
    }
}

#[test]
fn the_results_walk_crosses_labeled_values_as_their_values() {
    let (rt, seen, _) = runtime(&[]);
    let out = rt.execute(
        r#"const w = known("q", {}); w.p = Promise.resolve(3); return { p: Promise.resolve(1), a: known("a", [1, 2]), o: known("o", { x: 42 }), q: w.p }"#,
    );
    assert_eq!(
        out.json().unwrap(),
        json!({ "p": 1, "a": [1, 2], "o": { "x": 42 }, "q": 3 })
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].0, DecisionKind::Result);
    assert_eq!(seen[0].1, ["from:a", "from:o", "from:q"]);
}

#[test]
fn built_ins_see_through_labeled_arrays_and_objects() {
    let (sunk, _, result) = sinks(
        &[],
        r#"
        sink([[1], known("a", [2, 3])].flat())
        sink([1].flatMap(() => known("a", [2, 3])))
        const o = known("o", { x: 1 })
        const c = structuredClone({ a: o })
        sink(c.a === o)
        sink(c)
        sink(new Set([known("a", "x") + "_1", known("b", "y") + "_2"]).size)
        sink(new Set([known("a", "x") + "_1"]).has(undefined))
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    let from = |n: &str| vec![format!("from:{n}")];
    assert_eq!(sunk[0], (json!([1, 2, 3]), from("a")));
    assert_eq!(sunk[1], (json!([2, 3]), from("a")));
    assert_eq!(sunk[2], (json!(false), from("o")));
    assert_eq!(sunk[3], (json!({ "a": { "x": 1 } }), from("o")));
    assert_eq!(sunk[4].0, json!(2));
    assert_eq!(sunk[5].0, json!(false));
}

#[test]
fn yield_star_and_for_await_iterate_labeled_values() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"
        function* g() { yield* known("r", [1, 2]) }
        sink([...g()])
        async function* h() { yield* known("s", "ab") }
        for await (const v of h()) sink(v)
        for await (const v of known("t", [3])) sink(v)
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    let from = |n: &str| vec![format!("from:{n}")];
    assert_eq!(sunk[0], (json!([1, 2]), from("r")));
    assert_eq!(sunk[1], (json!("a"), from("s")));
    assert_eq!(sunk[2], (json!("b"), from("s")));
    assert_eq!(sunk[3], (json!(3), from("t")));
    assert!(
        seen.iter().all(|(k, _)| *k == DecisionKind::Iterate),
        "{seen:?}"
    );
}

#[test]
fn a_labeled_promise_or_thenable_settles_labeled() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"
        const o = known("r", {})
        o.p = Promise.resolve(1)
        sink(await o.p)
        o.p.then((v) => sink(v))
        await o.p
        o.then = (res) => res(7)
        sink(await o)
        o.q = Promise.reject(new Error("e"))
        try { await o.q } catch (e) { sink(e.message) }
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    let r = vec!["from:r".to_owned()];
    assert_eq!(sunk[0], (json!(1), r.clone()));
    assert_eq!(sunk[1], (json!(1), r.clone()));
    assert_eq!(sunk[2], (json!(7), r.clone()));
    assert_eq!(sunk[3], (json!("e"), r));
    // Calling a labeled thenable's `then` is a call of a labeled function.
    assert_eq!(seen, [(DecisionKind::Callee, vec!["from:r".to_owned()])]);
}

#[test]
fn an_error_made_of_labeled_values_keeps_their_labels() {
    let (sunk, _, result) = sinks(
        &[],
        r#"
        const e = new Error("x")
        e.message = secret("m")
        sink(e)
        sink(e.stack)
        sink(String(e))
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    let m = vec!["secret:m".to_owned()];
    assert_eq!(
        sunk[0],
        (json!({ "name": "Error", "message": "m" }), m.clone())
    );
    assert!(sunk[1].0.as_str().unwrap().starts_with("Error: m\n"));
    assert_eq!(sunk[1].1, m);
    assert_eq!(sunk[2], (json!("Error: m"), m));
    // Uncaught, what it is made of asks before it reaches the host; a refusal reaches it instead.
    let (rt, seen, _) = runtime(&[]);
    let out = rt.execute(r#"const e = new Error("x"); e.message = secret("m"); throw e"#);
    assert!(
        out.result
            .unwrap_err()
            .message
            .to_string()
            .starts_with("Error: m")
    );
    assert_eq!(seen.lock().unwrap().last().unwrap().0, DecisionKind::Result);
    let (rt, _, _) = runtime(&["secret:"]);
    let out = rt.execute(r#"await Promise.reject(new Error("boom " + secret("m")))"#);
    let e = out.result.unwrap_err();
    assert_eq!(e.kind.name(), "LabelCut");
    assert!(!e.message.to_string().contains("boom"), "{}", e.message);
}

#[test]
fn a_super_read_with_a_labeled_key_and_destructuring_see_through_it() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"
        class A {}
        A.prototype.k = 5
        class B extends A { m(k) { return super[k] } }
        sink(new B().m(known("k", "k")))
        try { const {} = known("n", null); sink("no throw") } catch (e) { sink(e.message) }
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(sunk[0], (json!(5), vec!["from:k".to_owned()]));
    assert_eq!(sunk[1].0, json!("Cannot destructure null as it is null."));
    assert_eq!(seen, [(DecisionKind::Key, vec!["from:k".to_owned()])]);
}

#[test]
fn label_sets_count_toward_the_heap_limit() {
    let (rt, _, _) = runtime(&[]);
    let rt = rt.limits(psychoscript::Limits {
        max_heap_bytes: Some(4 << 20),
        ..psychoscript::Limits::default()
    });
    // Nothing the loop makes stays reachable but its label sets.
    let out = rt.execute(
        r#"let v = known("k", 1); for (let i = 0; i < 1000000; i++) v = (v + known("k" + i, 0)) * 0; return 1"#,
    );
    let e = out.result.unwrap_err();
    assert!(
        e.message.to_string().contains("memory limit"),
        "{}",
        e.message
    );
}

#[test]
fn a_session_keeps_its_labels_across_a_save() {
    let code = r#"
        const s = secret("a")
        const held = { s, text: `x-${s}` }
        return {
            get() { return held.text },
            push() { sink(held); return 1 },
            branch() { return s ? "yes" : "no" },
            bad() { return { s, b: 1n } },
            good() { return 2 },
        }
    "#;
    let (rt, seen, _) = runtime(&[]);
    let (mut session, top) = rt.session(code, &psychoscript::ProgramOptions::new());
    assert!(top.result.is_ok(), "{:?}", top.result);
    // A call that fails after its result crossed leaves nothing for the next one to ask about.
    assert!(session.call("bad", &[]).result.is_err());
    let asked = seen.lock().unwrap().len();
    assert_eq!(session.call("good", &[]).json().unwrap(), json!(2));
    assert_eq!(seen.lock().unwrap().len(), asked);
    let state = session.save().unwrap();
    let bytes = psychoscript::to_bytes(&state);
    let (rt, seen, sunk) = runtime(&[]);
    let mut restored = rt
        .restore_session(&psychoscript::from_bytes(&bytes).unwrap())
        .unwrap();
    assert_eq!(restored.call("push", &[]).json().unwrap(), json!(1));
    assert_eq!(names(&sunk.lock().unwrap()[0].all_labels()), ["secret:a"]);
    assert_eq!(restored.call("branch", &[]).json().unwrap(), json!("yes"));
    assert_eq!(restored.call("get", &[]).json().unwrap(), json!("x-a"));
    let kinds: Vec<DecisionKind> = seen.lock().unwrap().iter().map(|d| d.0).collect();
    assert_eq!(kinds, [DecisionKind::Branch, DecisionKind::Result]);
}

#[test]
fn a_state_without_labels_keeps_the_format_of_a_build_without_them() {
    let tick = Tick::default();
    let (sunk, seen): (Sunk, Seen) = Default::default();
    let rt = suspending_runtime(&tick, &sunk, &seen);
    let program = rt.program(
        "const n = await tick(); sink(n); return n",
        &psychoscript::ProgramOptions::new(),
    );
    let suspender = program.suspender();
    let outcome = std::thread::scope(|scope| {
        let t = tick.clone();
        let h = scope.spawn(move || {
            while t.calls() == 0 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            loop {
                match suspender.suspend(None) {
                    Err(e) if !e.running.is_empty() => {
                        std::thread::sleep(std::time::Duration::from_millis(1))
                    }
                    r => return r,
                }
            }
        });
        let outcome = program.run_resumable().unwrap();
        h.join().unwrap().unwrap();
        outcome
    });
    let psychoscript::RunOutcome::Suspended(s) = outcome else {
        panic!("expected a suspended run");
    };
    assert_eq!(s.state.0["format"], json!(4));
    assert!(s.state.0["state"].get("labels").is_none());
    // So a runtime without labels resumes it.
    tick.open();
    let plain = Runtime::make().globals({
        let tick = tick.clone();
        move |_| {
            [
                (
                    "secret",
                    HostValue::from(HostFunction::new(|_, _| HostValue::Undefined)),
                ),
                (
                    "sink",
                    HostValue::from(HostFunction::new(|_, _| HostValue::Undefined)),
                ),
                ("tick", tick.function()),
            ]
        }
    });
    let out = match plain.resume(&s.state).unwrap().run_resumable().unwrap() {
        psychoscript::RunOutcome::Done(o) => o,
        psychoscript::RunOutcome::Suspended(_) => panic!("expected an ended run"),
    };
    assert_eq!(out.json().unwrap(), json!(1));
}

#[test]
fn a_labeled_frame_suspended_in_its_callback_resumes() {
    let ready = Arc::new(Mutex::new((false, 0usize)));
    let make = |ready: Arc<Mutex<(bool, usize)>>, sunk: Sunk| {
        let seen: Seen = Arc::default();
        Runtime::make()
            .labels(move |d: &Decision<'_>| {
                seen.lock().unwrap().push((d.kind, Vec::new(), d.location));
                Ok(Verdict::Allow)
            })
            .globals(move |_| {
                let (ready, sunk) = (ready.clone(), sunk.clone());
                [
                    (
                        "known",
                        HostValue::from(HostFunction::new(|args, _| {
                            let name = args[0].as_str().unwrap_or("").to_owned();
                            args.get(1)
                                .cloned()
                                .unwrap_or_default()
                                .labeled(labels(&[&format!("from:{name}")]))
                        })),
                    ),
                    (
                        "ready",
                        HostValue::from(HostFunction::new(move |_, _| {
                            let mut r = ready.lock().unwrap();
                            r.1 += 1;
                            // Never suspended, the run ends, and the test fails rather than hangs.
                            HostValue::Bool(r.0 || r.1 > 1_000_000)
                        })),
                    ),
                    (
                        "sink",
                        HostValue::from(HostFunction::new(move |args, _| {
                            sunk.lock()
                                .unwrap()
                                .push(args.into_iter().next().unwrap_or_default());
                            HostValue::Undefined
                        })),
                    ),
                ]
            })
    };
    let sunk: Sunk = Arc::default();
    let rt = make(ready.clone(), sunk.clone());
    let program = rt.program(
        "const r = known('r', [1, 2]).map((x) => { while (!ready()) {} return x * 10 }); sink(r); return 1",
        &psychoscript::ProgramOptions::new(),
    );
    let suspender = program.suspender();
    let outcome = std::thread::scope(|scope| {
        let r = ready.clone();
        let h = scope.spawn(move || {
            while r.lock().unwrap().1 == 0 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            loop {
                match suspender.suspend(None) {
                    Err(e) if !e.running.is_empty() => {
                        std::thread::sleep(std::time::Duration::from_millis(1))
                    }
                    r => return r,
                }
            }
        });
        let outcome = program.run_resumable().unwrap();
        h.join().unwrap().unwrap();
        outcome
    });
    let psychoscript::RunOutcome::Suspended(s) = outcome else {
        panic!("expected a suspended run");
    };
    assert!(sunk.lock().unwrap().is_empty());
    let bytes = psychoscript::to_bytes(&s.state);
    ready.lock().unwrap().0 = true;
    let fresh = make(ready.clone(), sunk.clone());
    let out = match fresh.resume_bytes(&bytes).unwrap().run_resumable().unwrap() {
        psychoscript::RunOutcome::Done(o) => o,
        psychoscript::RunOutcome::Suspended(_) => panic!("expected an ended run"),
    };
    assert_eq!(out.json().unwrap(), json!(1));
    let sunk = sunk.lock().unwrap();
    assert_eq!(
        sunk[0].clone().declassify(|_| true).to_json(),
        Some(json!([10, 20]))
    );
    assert_eq!(names(&sunk[0].all_labels()), ["from:r"]);
}

#[test]
fn a_labeled_run_survives_odd_calls_without_panicking() {
    let (rt, _, _) = runtime(&[]);
    let out = rt.execute(
        r#"const s = secret("a"); try { Object.assign() } catch (e) { return e.message }"#,
    );
    assert!(
        out.json()
            .unwrap()
            .as_str()
            .unwrap()
            .contains("Object.assign")
    );
}

#[test]
fn built_ins_that_store_a_labeled_object_keep_it_contained() {
    for code in [
        "const inner = {}; const w = known('w', {}); w.inner = inner; const a = [1].map(() => w.inner); try { inner.cycle = a; return 'stored' } catch (e) { return e.message }",
        "const inner = {}; const w = known('w', {}); w.inner = inner; const a = Array.from([1], () => w.inner); try { inner.cycle = a; return 'stored' } catch (e) { return e.message }",
        "const inner = {}; const w = known('w', {}); w.inner = inner; const a = Array.from({ length: 1 }, () => w.inner); try { inner.cycle = a; return 'stored' } catch (e) { return e.message }",
        "const inner = {}; const w = known('w', {}); w.inner = inner; const a = [w.inner]; try { inner.cycle = a; return 'stored' } catch (e) { return e.message }",
        "const o = known('k', {}); try { o.self = o; return 'stored' } catch (e) { return e.message }",
        "const o = known('k', {}); try { o['self'] = o; return 'stored' } catch (e) { return e.message }",
        "const a = known('k', []); try { a[0] = a; return 'stored' } catch (e) { return e.message }",
    ] {
        let (rt, _, _) = runtime(&[]);
        let message = rt.execute(code).json().unwrap();
        assert!(
            message.as_str().unwrap().contains("circular"),
            "{code}: {message}"
        );
    }
}

#[test]
fn an_abort_ends_the_run_where_the_decision_was() {
    let abort = |on: DecisionKind| {
        Runtime::make()
            .labels(move |d: &Decision<'_>| {
                Ok(if d.kind == on {
                    Verdict::Abort(Failure::new("PlanCut", "cut here").suggestions(["plan it"]))
                } else {
                    Verdict::Allow
                })
            })
            .globals(|_| {
                [(
                    "secret",
                    HostValue::from(HostFunction::new(|_, _| {
                        HostValue::from("x").labeled(labels(&["secret:x"]))
                    })),
                )]
            })
    };
    let out =
        abort(DecisionKind::Branch).execute("const s = secret()\nif (s) { return 1 }\nreturn 2");
    let e = out.result.unwrap_err();
    assert_eq!(e.kind.name(), "PlanCut");
    assert_eq!(e.location, Some((2, 1)));
    assert_eq!(e.suggestions.len(), 1);
    // Its message is the failure's as an uncaught refusal's is, with the stack where the decision was.
    let message = e.message.to_string();
    assert!(
        message.contains("cut here") && message.contains("at <program>:2:1"),
        "{message}"
    );
    // An abort while the unhandled rejections are reported is the run's outcome too.
    let out = abort(DecisionKind::Result).execute("const p = Promise.reject(secret()); return 1");
    assert_eq!(out.result.unwrap_err().kind.name(), "PlanCut");
    assert!(out.warnings.is_empty());
}

#[test]
fn a_session_calls_its_labeled_exports_as_they_are() {
    let code = r#"
        const w = known("w", {})
        w.a = 1
        w.get = function () { return this.a }
        w.f = () => 5
        w.via = { get g() { return w.f } }
        return w
    "#;
    let (rt, seen, _) = runtime(&[]);
    let (mut session, top) = rt.session(code, &psychoscript::ProgramOptions::new());
    assert!(top.result.is_ok(), "{:?}", top.result);
    seen.lock().unwrap().clear();
    // `this` is the exports with their labels: what it reads from them carries them to the result.
    assert_eq!(session.call("get", &[]).json().unwrap(), json!(1));
    let kinds: Vec<DecisionKind> = seen.lock().unwrap().iter().map(|d| d.0).collect();
    assert_eq!(kinds, [DecisionKind::Result]);
    assert_eq!(session.call("f", &[]).json().unwrap(), json!(5));
}

#[test]
fn a_session_getter_may_give_a_labeled_function() {
    let code = r#"
        const w = known("w", {})
        w.f = () => 5
        return { get f() { return w.f } }
    "#;
    let (rt, _, _) = runtime(&[]);
    let (mut session, top) = rt.session(code, &psychoscript::ProgramOptions::new());
    assert!(top.result.is_ok(), "{:?}", top.result);
    assert_eq!(session.call("f", &[]).json().unwrap(), json!(5));
}

#[test]
fn a_host_items_delete_that_answers_labeled_fails_and_nothing_after_it() {
    use psychoscript::Val;
    let rt = Runtime::make()
        .labels(|_: &Decision<'_>| Ok(Verdict::Allow))
        .globals(|_| {
            [
                (
                    "known",
                    HostValue::from(HostFunction::new(|args, _| {
                        args.get(1)
                            .cloned()
                            .unwrap_or_default()
                            .labeled(labels(&["from:k"]))
                    })),
                ),
                (
                    "make",
                    HostValue::from(HostFunction::direct(|ctx, args| {
                        ctx.host_items_with_delete(
                            args.get(0),
                            args.get(1),
                            args.get(2),
                            args.get(3),
                        )
                    })),
                ),
                (
                    "nothing",
                    HostValue::from(HostFunction::direct(|_, _| Ok(Val::undefined()))),
                ),
            ]
        });
    let out = rt.execute(
        r#"
        const hi = make(null, nothing, nothing, () => known("k", true))
        let message = ""
        try { delete hi.x } catch (e) { message = e.message }
        return [message, [3, 1].map((x) => x + 1)]
        "#,
    );
    let v = out.json().unwrap();
    assert!(v[0].as_str().unwrap().contains("labeled"), "{v}");
    assert_eq!(v[1], json!([4, 2]));
}

#[test]
fn the_memory_a_session_reports_counts_its_labels() {
    let (rt, _, _) = runtime(&[]);
    let measure = |code: &str| {
        let (session, top) = rt.session(code, &psychoscript::ProgramOptions::new());
        assert!(top.result.is_ok(), "{:?}", top.result);
        session.allocated_bytes().vm_tables
    };
    let few = measure("let v = known('k', 1); return 1");
    let many = measure(
        "let v = known('k', 1); for (let i = 0; i < 2000; i++) v = v + known('k' + i, 0); return 1",
    );
    assert!(many > few + 2000 * 16, "{few} {many}");
}

/// The state's own FNV-1a hash, as `snapshot.rs` writes it into `header.state`, so a test can re-sign a state it changed.
fn state_hash(state: &serde_json::Value) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in serde_json::to_vec(state).unwrap() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The state of `code` suspended at its first `await tick()`, in a runtime with labels on.
fn suspended(code: &str) -> psychoscript::Snapshot {
    let tick = Tick::default();
    let (sunk, seen): (Sunk, Seen) = Default::default();
    let rt = suspending_runtime(&tick, &sunk, &seen);
    let program = rt.program(code, &psychoscript::ProgramOptions::new());
    let suspender = program.suspender();
    let outcome = std::thread::scope(|scope| {
        let t = tick.clone();
        let h = scope.spawn(move || {
            while t.calls() == 0 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            loop {
                match suspender.suspend(None) {
                    Err(e) if !e.running.is_empty() => {
                        std::thread::sleep(std::time::Duration::from_millis(1))
                    }
                    r => return r,
                }
            }
        });
        let outcome = program.run_resumable().unwrap();
        h.join().unwrap().unwrap();
        outcome
    });
    let psychoscript::RunOutcome::Suspended(s) = outcome else {
        panic!("expected a suspended run");
    };
    s.state
}

/// The first array in `j` that `pick` takes, replaced by `with`.
fn replace_first(
    j: &mut serde_json::Value,
    pick: &dyn Fn(&serde_json::Value) -> bool,
    with: &dyn Fn(&serde_json::Value) -> serde_json::Value,
) -> bool {
    if pick(j) {
        *j = with(j);
        return true;
    }
    match j {
        serde_json::Value::Array(items) => items.iter_mut().any(|i| replace_first(i, pick, with)),
        serde_json::Value::Object(map) => map.values_mut().any(|v| replace_first(v, pick, with)),
        _ => false,
    }
}

#[test]
fn a_state_without_labels_can_t_hold_what_only_labels_make() {
    let state = suspended(
        "const p = new Promise(() => {}); p.then(() => 1); Array.prototype.zz = 1; const n = await tick(); return n",
    );
    assert!(state.0["state"].get("labels").is_none());
    let tick = Tick::default();
    let (sunk, seen): (Sunk, Seen) = Default::default();
    let rt = suspending_runtime(&tick, &sunk, &seen);
    assert!(rt.resume(&state).is_ok());
    // A reaction that labels what it settles, smuggled into a state that has no labels.
    let mut forged = state.clone();
    let found = replace_first(
        &mut forged.0["state"],
        &|j| j.get(0).and_then(serde_json::Value::as_str) == Some("then"),
        &|j| json!(["relabel", j[3], 7]),
    );
    assert!(found);
    forged.0["header"]["state"] = json!(state_hash(&forged.0["state"]));
    let e = rt.resume(&forged).err().unwrap();
    assert!(e.message.contains("labels"), "{}", e.message);
    // A changed built-in saved twice, the second over the first.
    let mut forged = state.clone();
    let changed = forged.0["state"]["changed"].as_array_mut().unwrap();
    assert!(!changed.is_empty());
    let again = changed[0].clone();
    changed.push(again);
    forged.0["header"]["state"] = json!(state_hash(&forged.0["state"]));
    let e = rt.resume(&forged).err().unwrap();
    assert!(e.message.contains("twice"), "{}", e.message);
}

#[test]
fn a_deleted_built_in_and_the_collector_leave_the_label_tables_whole() {
    let (rt, _, _) = runtime(&[]);
    let rt = rt.limits(psychoscript::Limits {
        max_heap_bytes: Some(1024 * 1024),
        ..psychoscript::Limits::default()
    });
    let (mut session, top) = rt.session(
        r#"const s = known("k", 1); return { get() { return s } }"#,
        &psychoscript::ProgramOptions::new(),
    );
    assert!(top.result.is_ok(), "{:?}", top.result);
    let out = session.eval_module(
        r#"
        const h = new Headers()
        const m = "getSet" + "Cookie"
        delete Headers.prototype[m]
        for (let i = 0; i < 40000; i++) { const o = { ["dyn_gc_key_" + i]: "val_" + i } }
        "#,
        "mod1.js",
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    let state = session.save().unwrap();
    let (rt, _, _) = runtime(&[]);
    let mut restored = rt.restore_session(&state).unwrap();
    assert_eq!(restored.call("get", &[]).json().unwrap(), json!(1));
}

#[test]
fn a_state_without_labels_can_t_hide_a_labeled_frame_in_an_async_generator() {
    let state = suspended(
        "async function* g() { yield 1; yield 2 } const it = g(); await it.next(); const n = await tick(); return n",
    );
    assert!(state.0["state"].get("labels").is_none());
    let mut forged = state.clone();
    // The generator's own frame, in the async generator's state, made a frame running in label mode.
    let found = replace_first(
        &mut forged.0["state"],
        &|j| {
            j.as_array().is_some_and(|a| a.len() > 7)
                && j[7].get(0).and_then(serde_json::Value::as_str) == Some("g")
        },
        &|j| {
            let mut f = j.clone();
            f[0] = json!(0);
            f[1] = json!(0);
            f[7] = json!(["x", 22, 0]);
            f[9] = json!(u32::MAX);
            f
        },
    );
    assert!(found);
    forged.0["header"]["state"] = json!(state_hash(&forged.0["state"]));
    let tick = Tick::default();
    let (sunk, seen): (Sunk, Seen) = Default::default();
    let rt = suspending_runtime(&tick, &sunk, &seen);
    let e = rt.resume(&forged).err().unwrap();
    assert!(e.message.contains("labels"), "{}", e.message);
}

#[test]
fn a_labeled_then_or_to_json_is_called() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"
        const w = known("w", {})
        w.t = { fn(res) { res(42) }, get then() { return this.fn } }
        sink(await w.t)
        w.f = (res) => res(43)
        sink(await { then: w.f })
        w.u = { then: w.f }
        sink(await w.u)
        w.o = { fn() { return 44 }, get toJSON() { return this.fn } }
        sink(JSON.stringify({ a: w.o }))
        w.g = () => 45
        sink(JSON.stringify({ a: { toJSON: w.g } }))
        return { a: { toJSON: w.g }, p: Promise.resolve(1) }
        "#,
    );
    assert_eq!(result, Ok(json!({ "a": 45, "p": 1 })));
    let w = vec!["from:w".to_owned()];
    assert_eq!(sunk[0], (json!(42), w.clone()));
    assert_eq!(sunk[1].0, json!(43));
    assert_eq!(sunk[2], (json!(43), w.clone()));
    assert_eq!(sunk[3], (json!(r#"{"a":44}"#), w));
    assert_eq!(sunk[4].0, json!(r#"{"a":45}"#));
    // Calling each labeled function asks first.
    assert!(
        seen.iter()
            .all(|(k, _)| matches!(k, DecisionKind::Callee | DecisionKind::Result)),
        "{seen:?}"
    );
}

#[test]
fn a_labeled_value_s_to_json_in_the_result_crosses_its_labels() {
    let code = r#"const w = known("w", {}); w.o = { toJSON() { return 44 } }; return { p: Promise.resolve(1), a: w.o }"#;
    let (rt, seen, _) = runtime(&[]);
    let out = rt.execute(code);
    assert_eq!(out.json().unwrap(), json!({ "p": 1, "a": 44 }));
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.last().map(|d| (d.0, d.1.clone())),
        Some((DecisionKind::Result, vec!["from:w".to_owned()]))
    );
    // Refused, the result doesn't cross.
    let (rt, _, _) = runtime(&["from:"]);
    let out = rt.execute(code);
    assert_eq!(out.result.unwrap_err().kind.name(), "LabelCut");
}

// ---------- derivations (`Runtime::derivations`) ----------

/// What the derivation hook was asked: the operation, the labels, where, the inputs and the result (as JSON, labels
/// off; a labeled input as `["labeled", value]`).
type Derivations = Arc<Mutex<Vec<(String, Vec<String>, Option<(u32, u32)>, serde_json::Value)>>>;

fn derived_json(v: &HostValue) -> serde_json::Value {
    match v.labels() {
        Some(_) => json!(["labeled", derived_json(v.unlabeled())]),
        None => v
            .clone()
            .declassify(|_| true)
            .to_json()
            .unwrap_or(serde_json::Value::Null),
    }
}

/// A runtime with derivations of `pending:` and `secret:` values asked about, and the globals of `runtime`, with
/// `pending(name, v)` the value `v` labeled `pending:name`. The decision hook records each decision and allows it;
/// `answer` answers each derivation, which is recorded with its inputs and result.
fn derive_runtime(
    answer: impl Fn(&Derivation<'_>) -> Result<Derived, Failure> + Send + Sync + 'static,
) -> (Runtime, Seen, Sunk, Derivations) {
    derive_runtime_picking(
        |l| l.as_str().starts_with("pending:") || l.as_str().starts_with("secret:"),
        answer,
    )
}

/// `derive_runtime` with the labels `pick` picks asked about.
fn derive_runtime_picking(
    pick: impl Fn(&Label) -> bool + Send + Sync + 'static,
    answer: impl Fn(&Derivation<'_>) -> Result<Derived, Failure> + Send + Sync + 'static,
) -> (Runtime, Seen, Sunk, Derivations) {
    let seen: Seen = Arc::default();
    let sunk: Sunk = Arc::default();
    let asked: Derivations = Arc::default();
    let (s, k, a) = (seen.clone(), sunk.clone(), asked.clone());
    let labeled = |prefix: &'static str| {
        HostValue::from(HostFunction::new(move |args, _| {
            let name = args[0].as_str().unwrap_or("").to_owned();
            args.get(1)
                .cloned()
                .unwrap_or_default()
                .labeled(labels(&[&format!("{prefix}{name}")]))
        }))
    };
    let rt = Runtime::make()
        .labels(move |d: &Decision<'_>| {
            let names: Vec<String> = d.labels.iter().map(|l| l.as_str().to_owned()).collect();
            s.lock().unwrap().push((d.kind, names, d.location));
            Ok(Verdict::Allow)
        })
        .derivations(pick, move |d| {
            let inputs: Vec<serde_json::Value> = d.inputs().iter().map(derived_json).collect();
            a.lock().unwrap().push((
                d.op.to_owned(),
                names(d.labels).into_iter().map(str::to_owned).collect(),
                d.location,
                json!([inputs, derived_json(&d.result())]),
            ));
            answer(d)
        })
        .globals(move |_| {
            let k = k.clone();
            [
                (
                    "secret",
                    HostValue::from(HostFunction::new(|args, _| {
                        let name = args[0].as_str().unwrap_or("").to_owned();
                        HostValue::from(name.clone()).labeled(labels(&[&format!("secret:{name}")]))
                    })),
                ),
                ("pending", labeled("pending:")),
                ("known", labeled("from:")),
                (
                    "sink",
                    HostValue::from(HostFunction::new(move |args, _| {
                        k.lock()
                            .unwrap()
                            .push(args.into_iter().next().unwrap_or_default());
                        HostValue::Undefined
                    })),
                ),
            ]
        });
    (rt, seen, sunk, asked)
}

fn ops(asked: &Derivations) -> Vec<(String, serde_json::Value)> {
    asked
        .lock()
        .unwrap()
        .iter()
        .map(|(op, _, _, io)| (op.clone(), io.clone()))
        .collect()
}

/// Each operation that derives a value from a picked label asks, after it has its result: the operators, a template,
/// a conversion that changes a value's type, a member of a labeled string, a built-in. Allowed, the result carries
/// the labels as before; a value with only labels the host didn't pick asks nothing.
#[test]
fn each_derivation_of_a_picked_label_asks() {
    let (rt, seen, sunk, asked) = derive_runtime(|_| Ok(Derived::Allow));
    let out = rt.execute(
        r#"const p = pending("port", 8080)
        const s = secret("key")
        sink(p + 1)
        sink(-p)
        sink(p === null)
        sink(typeof p)
        sink(!p)
        sink(`${p}`)
        sink(`a${s}`)
        sink(s.length)
        sink(s.trim())
        sink(Math.min(p, 1024))
        sink(known("n", 1) + 1)
        sink(p * 2 + 1)
        sink("k" in pending("r", { k: 1 }))
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    let l = |v: serde_json::Value| json!(["labeled", v]);
    assert_eq!(
        ops(&asked),
        [
            ("+".to_owned(), json!([[l(json!(8080)), 1], 8081])),
            ("-".to_owned(), json!([[l(json!(8080))], -8080])),
            ("===".to_owned(), json!([[l(json!(8080)), null], false])),
            ("typeof".to_owned(), json!([[l(json!(8080))], "number"])),
            ("!".to_owned(), json!([[l(json!(8080))], false])),
            ("String".to_owned(), json!([[l(json!(8080))], "8080"])),
            (
                "template".to_owned(),
                json!([["a", l(json!("key"))], "akey"])
            ),
            ("get".to_owned(), json!([[l(json!("key")), "length"], 3])),
            (
                "String.prototype.trim".to_owned(),
                json!([[l(json!("key"))], "key"])
            ),
            (
                "Math.min".to_owned(),
                json!([[{}, l(json!(8080)), 1024], 1024])
            ),
            ("*".to_owned(), json!([[l(json!(8080)), 2], 16160])),
            ("+".to_owned(), json!([[l(json!(16160)), 1], 16161])),
            ("in".to_owned(), json!([["k", l(json!({ "k": 1 }))], true])),
        ]
    );
    let sunk = sunk.lock().unwrap();
    assert_eq!(sunk.len(), 13);
    // Allowed, every result carries its labels; the one without a picked label asked nothing and still carries its own.
    assert!(sunk.iter().all(|v| !v.all_labels().is_empty()));
    assert!(seen.lock().unwrap().is_empty());
}

/// A host that knows what a pending value will be like answers questions about it where they are asked: `typeof` gives
/// the declared type and a null check its answer, without labels, so the branches on them, here or later, decide
/// nothing labeled. It can give a labeled value of its own, too.
#[test]
fn the_hook_can_give_a_derivation_s_value() {
    let (rt, seen, sunk, _) = derive_runtime(|d| {
        Ok(match d.op {
            "typeof" => Derived::Give(HostValue::from("number")),
            "!==" if matches!(d.inputs().get(1), Some(HostValue::Null)) => {
                Derived::Give(HostValue::Bool(true))
            }
            "Math.min" => {
                Derived::Give(HostValue::from(0.0).labeled(labels(&["pending:port.min"])))
            }
            _ => Derived::Allow,
        })
    });
    let out = rt.execute(
        r#"const p = pending("port", 8080)
        const t = typeof p
        if (t === "number") sink("typed")
        const there = p !== null
        sink(there)
        if (there) sink("there")
        while (p !== null) { sink("loop"); break }
        sink(Math.min(p, 1024))
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    let sunk = sunk.lock().unwrap();
    let plain: Vec<serde_json::Value> = sunk
        .iter()
        .map(|v| v.to_json().unwrap_or_default())
        .collect();
    assert_eq!(
        &plain[..4],
        [json!("typed"), json!(true), json!("there"), json!("loop")]
    );
    assert!(sunk[..4].iter().all(|v| v.all_labels().is_empty()));
    assert_eq!(names(&sunk[4].all_labels()), ["pending:port.min"]);
    assert_eq!(sunk[4].unlabeled().as_f64(), Some(0.0));
    // Nothing labeled decided a branch.
    assert!(
        seen.lock().unwrap().is_empty(),
        "{:?}",
        seen.lock().unwrap()
    );
}

/// A derivation the hook ends the run at ends it there, where the operation is, and not where its result is used
/// later: no `catch` or `finally` runs. A failure it throws is the program's to catch, at the operation.
#[test]
fn the_hook_can_end_the_run_or_fail_at_the_operation() {
    let (rt, _, sunk, _) = derive_runtime(|d| match d.op {
        "Math.min" => Ok(Derived::Abort(Failure::new(
            "Cut",
            "Math.min of a pending value",
        ))),
        "String.prototype.trim" => Err(Failure::new("SecretOp", "trim of a secret")),
        _ => Ok(Derived::Allow),
    });
    let out = rt.execute(
        r#"const p = pending("port", 8080)
        try {
          const m = Math.min(p, 1024)
          sink(m)
        } catch (e) {
          sink("caught")
        } finally {
          sink("finally")
        }"#,
    );
    let e = out.result.unwrap_err();
    assert_eq!(e.kind.name(), "Cut");
    assert_eq!(e.location, Some((3, 21)));
    assert!(sunk.lock().unwrap().is_empty());

    let (rt, _, sunk, _) = derive_runtime(|d| match d.op {
        "String.prototype.trim" => Err(Failure::new("SecretOp", "trim of a secret")),
        _ => Ok(Derived::Allow),
    });
    let out = rt.execute(
        r#"const s = secret("key")
        try { s.trim() } catch (e) { sink(e.message) }
        return 1"#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    assert_eq!(sunk.lock().unwrap()[0].as_str(), Some("trim of a secret"));
}

/// A built-in asks about what it gives even when that is what it took (`trim` of text without spaces, a `slice`
/// longer than the text): the host sees the operation, not only a change of value. A built-in another built-in calls
/// doesn't ask: the outer one asks once for its result. One that runs in steps, calling the program, asks when it
/// returns.
#[test]
fn a_built_in_asks_for_its_result_once() {
    let (rt, _, _, asked) = derive_runtime(|_| Ok(Derived::Allow));
    let out = rt.execute(
        r#"const s = secret("key")
        sink(s.slice(0, 1000))
        sink(s.normalize())
        sink([s].toString())
        sink(JSON.stringify({ get a() { return s } }))
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    let asked: Vec<String> = asked.lock().unwrap().iter().map(|a| a.0.clone()).collect();
    assert_eq!(
        asked,
        [
            "String.prototype.slice",
            "String.prototype.normalize",
            "Array.prototype.toString",
            "JSON.stringify"
        ]
    );
}

/// A comparison fused with the jump that branches on it is the same two steps, a derivation and then a branch on its
/// value: given a plain answer, the branch decides nothing labeled; allowed, it is a branch on a labeled value.
#[test]
fn a_fused_comparison_derives_then_branches() {
    let (rt, seen, sunk, asked) = derive_runtime(|d| {
        Ok(match d.op {
            "<" => Derived::Give(HostValue::Bool(true)),
            _ => Derived::Allow,
        })
    });
    let out = rt.execute(
        r#"const p = pending("n", 50)
        for (let i = 0; i < p; i++) { sink(i); if (i > 1) break }
        if (p < 10) sink("small")
        if (p >= 10) sink("big")
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    let sunk: Vec<serde_json::Value> = sunk
        .lock()
        .unwrap()
        .iter()
        .map(|v| v.to_json().unwrap_or_default())
        .collect();
    assert_eq!(
        sunk,
        [json!(0), json!(1), json!(2), json!("small"), json!("big")]
    );
    let ops: Vec<String> = asked.lock().unwrap().iter().map(|a| a.0.clone()).collect();
    assert_eq!(ops, ["<", "<", "<", "<", ">="]);
    // Only the comparison the hook allowed is a labeled branch.
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, DecisionKind::Branch);
    assert_eq!(seen[0].1, ["pending:n"]);
}

/// Derivations are asked about at the operation's place, in a named module by its name; a value without a picked label
/// asks nothing, one with a picked label among others asks with all of them.
#[test]
fn a_derivation_is_located_and_carries_all_its_labels() {
    let (rt, _, _, asked) = derive_runtime(|_| Ok(Derived::Allow));
    let out = rt.execute(
        r#"const k = known("n", 2)
        const p = pending("p", 3)
        sink(k * 2)
        sink(k * p)"#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].0, "*");
    assert_eq!(asked[0].1, ["from:n", "pending:p"]);
    assert_eq!(asked[0].2, Some((4, 14)));
}

/// The labels a derivation asks about are the resuming runtime's to pick: a saved session restored in a runtime that
/// picks other labels asks about those.
#[test]
fn which_labels_derivations_ask_about_is_the_resuming_runtime_s() {
    use psychoscript::ProgramOptions;
    let (rt, _, _, asked) = derive_runtime(|_| Ok(Derived::Allow));
    let code = r#"const k = known("n", 2); const p = pending("p", 3); return { f() { return [k + 1, p + 1] } }"#;
    let (mut session, _) = rt.session(code, &ProgramOptions::new());
    session.call("f", &[]).result.unwrap();
    assert_eq!(asked.lock().unwrap().len(), 1);
    let saved = session.save().unwrap();
    // A runtime that picks `from:` labels instead.
    let (rt2, _, _, picked) =
        derive_runtime_picking(|l| l.as_str().starts_with("from:"), |_| Ok(Derived::Allow));
    let mut restored = rt2.restore_session(&saved).unwrap();
    restored.call("f", &[]).result.unwrap();
    let picked = picked.lock().unwrap();
    assert_eq!(picked.len(), 1);
    assert_eq!(picked[0].1, ["from:n"]);
}

/// Adversarial: derivations in the corners a program can reach them from. Each asks once, where it is: a member of a
/// labeled string by a computed index, `delete`, a unary `+` of text (not of a number), a compound assignment, a
/// `switch` case, an operation in a callback a built-in calls and in a getter `JSON.stringify` reads, a union of more
/// labels than a set holds flat, a value the hook gave with a label it doesn't pick (which then asks nothing).
#[test]
fn derivations_ask_from_every_corner() {
    let (rt, _, sunk, asked) = derive_runtime(|d| {
        Ok(match d.op {
            "%" => Derived::Give(HostValue::from(1.0).labeled(labels(&["from:given"]))),
            _ => Derived::Allow,
        })
    });
    let out = rt.execute(
        r#"const s = secret("abc")
        const p = pending("n", 7)
        const o = pending("o", { a: 1 })
        sink(s[1])
        sink(delete o.a)
        sink(+pending("t", "5"))
        sink(+p)
        let x = 1; x += p; sink(x)
        switch (p) { case 7: sink("seven") }
        sink([1].map((i) => i + p))
        sink(JSON.stringify({ get v() { return p * 2 } }))
        let wide = 0
        for (let i = 0; i < 10; i++) wide += known("k" + i, 1)
        sink(wide + p)
        const g = p % 2
        sink(g + 1)
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    let ops: Vec<String> = asked.lock().unwrap().iter().map(|a| a.0.clone()).collect();
    assert_eq!(
        ops,
        [
            "get",
            "delete",
            "+",
            "+",
            "===",
            "+",
            "*",
            "JSON.stringify",
            "+",
            "%"
        ]
    );
    let asked = asked.lock().unwrap();
    // The union of eleven labels still asks, with all of them.
    assert_eq!(asked[8].1.len(), 11);
    assert!(asked[8].1.contains(&"pending:n".to_owned()));
    let sunk = sunk.lock().unwrap();
    assert_eq!(names(&sunk.last().unwrap().all_labels()), ["from:given"]);
}

/// Adversarial: a derivation the hook refuses inside a callback, a getter or a replacer is thrown there and unwinds
/// through the built-in that called it, to the program's `catch`; one it ends the run at ends it from there too.
#[test]
fn a_refused_derivation_inside_a_built_in_unwinds_through_it() {
    let (rt, _, sunk, _) = derive_runtime(|d| match d.op {
        "*" => Err(Failure::new("Refused", "no")),
        "-" => Ok(Derived::Abort(Failure::new("Cut", "cut"))),
        _ => Ok(Derived::Allow),
    });
    let out = rt.execute(
        r#"const p = pending("n", 7)
        try { [1, 2].map((i) => i * p) } catch (e) { sink(e.message) }
        try { JSON.stringify({ get v() { return p * 2 } }) } catch (e) { sink(e.message) }
        try { JSON.stringify([1], (k, v) => (k === "0" ? p * v : v)) } catch (e) { sink(e.message) }
        try { [3, 1].sort((a, b) => a - p) } catch (e) { sink("caught") } finally { sink("finally") }
        "#,
    );
    let e = out.result.unwrap_err();
    assert_eq!(e.kind.name(), "Cut");
    assert_eq!(e.location.map(|l| l.0), Some(5));
    let sunk: Vec<serde_json::Value> = sunk
        .lock()
        .unwrap()
        .iter()
        .map(|v| v.to_json().unwrap_or_default())
        .collect();
    assert_eq!(sunk, [json!("no"), json!("no"), json!("no")]);
}

/// Without `Runtime::derivations`, or with labels it doesn't pick, nothing asks and every result carries its labels as
/// before.
#[test]
fn derivations_of_labels_nobody_picked_ask_nothing() {
    let (rt, _, sunk, asked) =
        derive_runtime_picking(|l| l.as_str() == "nobody", |_| Ok(Derived::Allow));
    let out = rt.execute(
        r#"const p = pending("n", 7); sink(p + 1); sink(typeof p); sink(Math.min(p, 1)); sink(`${secret("a")}-`)"#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    assert!(asked.lock().unwrap().is_empty());
    assert!(
        sunk.lock()
            .unwrap()
            .iter()
            .all(|v| !v.all_labels().is_empty())
    );
}

/// Adversarial: a value that shares its parts (a DAG) is copied out once each place it is, so a copy-out has a budget
/// (`COPY_BYTES`): thirty levels of `{ a: o, b: o }` would be 2^31 values, 64 copies of a megabyte of text 64 MB.
/// What is past the budget or deeper than `max_value_depth` is undefined.
#[test]
fn a_derivation_s_copy_out_has_a_budget_and_a_depth() {
    let (rt, _, sunk, asked) = derive_runtime(|d| {
        let inputs = d.inputs();
        let size = serde_json::to_string(&derived_json(&inputs[0]))
            .unwrap()
            .len();
        assert!(size < 16 << 20, "{size}");
        Ok(Derived::Allow)
    });
    let started = std::time::Instant::now();
    let out = rt.execute(
        r#"let o = { v: 1 }
        for (let i = 0; i < 30; i++) o = { a: o, b: o }
        sink(o === pending("dag", 1))
        const t = "x".repeat(1 << 20)
        sink(Array(64).fill(t) === pending("text", 1))
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    assert_eq!(asked.lock().unwrap().len(), 2);
    assert_eq!(sunk.lock().unwrap().len(), 2);

    // Holes take their slots, and keys their text: both count.
    let (rt, _, _, asked) = derive_runtime(|d| {
        let inputs = d.inputs();
        let size = serde_json::to_string(&derived_json(&inputs[0]))
            .unwrap()
            .len();
        assert!(size < 16 << 20, "{size}");
        Ok(Derived::Allow)
    });
    let started = std::time::Instant::now();
    let out = rt.execute(
        r#"let a = Array(2000)
        for (let i = 0; i < 18; i++) { const n = Array(2000); n[0] = a; n[1] = a; a = n }
        sink(a === pending("holes", 1))
        const k = "k".repeat(1 << 14)
        let o = { v: 1 }
        for (let i = 0; i < 18; i++) o = { [k + "a"]: o, [k + "b"]: o }
        sink(o === pending("keys", 1))
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    assert_eq!(asked.lock().unwrap().len(), 2);

    let (rt, _, _, asked) = derive_runtime(|_| Ok(Derived::Allow));
    let rt = rt.limits(psychoscript::Limits {
        max_value_depth: Some(2),
        ..psychoscript::Limits::default()
    });
    let out = rt.execute(r#"sink({ a: { b: { c: 1 } }, n: 1 } === pending("n", 1))"#);
    assert!(out.result.is_ok(), "{:?}", out.result);
    assert_eq!(
        ops(&asked),
        [(
            "===".to_owned(),
            // `b`, past the depth, is undefined, which JSON leaves out.
            json!([[{ "a": {}, "n": 1 }, ["labeled", 1]], false])
        )]
    );
}

/// Adversarial: a key that converts to a labeled string's own member (`0n`, `[0]`, `["length"]`, an object's
/// `toString`) reads its text as `s[0]` does, so it asks; the key converts once.
#[test]
fn a_member_of_labeled_text_asks_whatever_its_key_converts_from() {
    let (rt, _, sunk, asked) = derive_runtime(|_| Ok(Derived::Allow));
    let out = rt.execute(
        r#"const s = secret("key")
        let calls = 0
        const k = { toString() { calls++; return "2" } }
        sink(s[0n])
        sink(s[[1]])
        sink(s[["length"]])
        sink(s[k])
        sink(s[true])
        return calls
        "#,
    );
    assert_eq!(out.result.unwrap(), json!(1));
    let l = |v: serde_json::Value| json!(["labeled", v]);
    assert_eq!(
        ops(&asked),
        [
            ("get".to_owned(), json!([[l(json!("key")), null], "k"])),
            ("get".to_owned(), json!([[l(json!("key")), [1]], "e"])),
            ("get".to_owned(), json!([[l(json!("key")), ["length"]], 3])),
            // An object key converts before the read, in its own step.
            ("get".to_owned(), json!([[l(json!("key")), "2"], "y"])),
        ]
    );
    let sunk = sunk.lock().unwrap();
    assert_eq!(sunk.len(), 5);
    // Not a member of the text: read through it, with its labels, asking nothing.
    assert!(!sunk[4].all_labels().is_empty());
}

/// Adversarial: a character taken from labeled text by destructuring, a loop, a spread or `yield*` is made of the
/// text as `s[i]` is: each asks (`get`, at its index), and the hook can refuse it.
#[test]
fn characters_taken_from_labeled_text_ask() {
    let (rt, _, sunk, asked) = derive_runtime(|_| Ok(Derived::Allow));
    let out = rt.execute(
        r#"const s = secret("ab")
        const [c0, c1] = s
        sink(c0 + c1)
        for (const c of s) sink(c)
        sink([...s].length)
        sink({ ...s })
        function* g() { yield* s }
        sink([...g()].join(""))
        const [e] = secret("\u{1F600}x")
        sink(e)
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    let l = |v: serde_json::Value| json!(["labeled", v]);
    let gets: Vec<serde_json::Value> = ops(&asked)
        .into_iter()
        .filter(|(op, _)| op == "get")
        .map(|(_, io)| io)
        .collect();
    let at = |i: u32, c: &str| json!([[l(json!("ab")), i], c]);
    let key = |k: &str, c: &str| json!([[l(json!("ab")), k], c]);
    assert_eq!(
        gets,
        [
            at(0, "a"),
            at(1, "b"),
            at(0, "a"),
            at(1, "b"),
            at(0, "a"),
            at(1, "b"),
            key("0", "a"),
            key("1", "b"),
            at(0, "a"),
            at(1, "b"),
            json!([[l(json!("\u{1F600}x")), 0], "\u{1F600}"]),
        ]
    );
    let sunk = sunk.lock().unwrap();
    // What is made of the characters carries the text's labels; how many there are was the loop's decision.
    for i in [0, 1, 2, 4, 5, 6] {
        assert!(!sunk[i].all_labels().is_empty(), "{i}");
    }
    drop(sunk);

    let (rt, _, _, _) = derive_runtime(|d| match d.op {
        "get" => Err(Failure::new("ReadRefused", "no characters of it")),
        _ => Ok(Derived::Allow),
    });
    for code in [
        r#"const [c] = secret("ab")"#,
        r#"for (const c of secret("ab")) {}"#,
        r#"[...secret("ab")]"#,
        r#"({ ...secret("ab") })"#,
        r#"function* g() { yield* secret("ab") } [...g()]"#,
    ] {
        let out = rt.execute(code);
        let e = out.result.expect_err(code);
        assert!(
            e.message.to_string().contains("no characters of it"),
            "{code}: {e:?}"
        );
    }
}

/// Adversarial: `new` of a built-in that runs in steps (`new Date` converting an object through its `valueOf`) is
/// `new Date`, as one that doesn't is, also when the run's first labeled value is met in its steps.
#[test]
fn new_of_a_built_in_that_runs_in_steps_is_new_of_it() {
    let (rt, _, sunk, asked) = derive_runtime(|_| Ok(Derived::Allow));
    let out = rt.execute(
        r#"sink(new Date(pending("p", 1000)).getTime())
        sink(new Date({ valueOf() { return pending("p", 1000) } }).getTime())
        sink(Date(pending("p", 1000)).length > 0)
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    let names: Vec<String> = ops(&asked).into_iter().map(|(op, _)| op).collect();
    assert_eq!(
        names,
        [
            "new Date",
            "Date.prototype.getTime",
            "new Date",
            "Date.prototype.getTime",
            "Date",
            "get",
            ">"
        ]
    );
    assert_eq!(sunk.lock().unwrap().len(), 3);

    // The run's first labeled value is met in the steps: the frame running then is named as well.
    let (rt, _, _, asked) = derive_runtime(|_| Ok(Derived::Allow));
    let out = rt.execute(
        r#"const d = new Date({ valueOf() { return pending("p", 1000) } })
        return [].concat([1]).map((x) => x + pending("q", 1)).length + d.getTime()"#,
    );
    assert_eq!(out.result.unwrap(), json!(1001));
    let names: Vec<String> = ops(&asked).into_iter().map(|(op, _)| op).collect();
    assert_eq!(names, ["new Date", "+", "Date.prototype.getTime", "+"]);
    for (code, op) in [
        (
            r#"function* g() { yield pending("p", 1) } return new Set(g()).size"#,
            "new Set",
        ),
        (
            r#"function* g() { yield [pending("k", 1), 2] } return new Map(g()).size"#,
            "new Map",
        ),
    ] {
        let (rt, _, _, asked) = derive_runtime(|_| Ok(Derived::Allow));
        let out = rt.execute(code);
        assert!(out.result.is_ok(), "{code}: {:?}", out.result);
        let names: Vec<String> = ops(&asked).into_iter().map(|(op, _)| op).collect();
        assert!(names.contains(&op.to_owned()), "{code}: {names:?}");
        assert!(!names.iter().any(|n| n == &op[4..]), "{code}: {names:?}");
    }
}

/// Adversarial: `++` of a labeled BigInt converts it with ToNumeric, which gives it back as it is: one derivation,
/// `++`. A loop whose index converts through `valueOf` compares with its labeled limit as any loop does: a
/// derivation, then a branch.
#[test]
fn increments_derive_what_they_do() {
    let (rt, seen, sunk, asked) = derive_runtime(|_| Ok(Derived::Allow));
    let out = rt.execute(
        r#"let x = BigInt(pending("b", 5))
        x++
        sink(typeof x)
        let n = pending("n", 3)
        let c = 0
        for (let i = 0; i < n; i++) {
            c++
            if (i === 0) i = { valueOf() { return 1 } }
        }
        return c
        "#,
    );
    assert_eq!(out.result.unwrap(), json!(2));
    let names: Vec<String> = ops(&asked).into_iter().map(|(op, _)| op).collect();
    assert_eq!(names[..3], ["BigInt", "++", "typeof"]);
    // Each comparison with the limit asks, the one after `valueOf` too, and so does the branch on each.
    assert_eq!(names[3..], ["<", "<", "<"]);
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(k, _, _)| *k == DecisionKind::Branch)
            .count(),
        3
    );
    assert_eq!(sunk.lock().unwrap().len(), 1);
}

/// A built-in's `new` running in steps is `new` of it after a suspend in its steps too: the frame's entry keeps it.
#[test]
fn new_of_a_built_in_suspended_in_its_steps_is_new_of_it() {
    let ready = Arc::new(Mutex::new((false, 0usize)));
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let make = |ready: Arc<Mutex<(bool, usize)>>, asked: Arc<Mutex<Vec<String>>>| {
        Runtime::make()
            .labels(|_: &Decision<'_>| Ok(Verdict::Allow))
            .derivations(
                |l| l.as_str().starts_with("pending:"),
                move |d| {
                    asked.lock().unwrap().push(d.op.to_owned());
                    Ok(Derived::Allow)
                },
            )
            .globals(move |_| {
                let ready = ready.clone();
                [
                    (
                        "pending",
                        HostValue::from(HostFunction::new(|args, _| {
                            args.get(1)
                                .cloned()
                                .unwrap_or_default()
                                .labeled(labels(&["pending:p"]))
                        })),
                    ),
                    (
                        "ready",
                        HostValue::from(HostFunction::new(move |_, _| {
                            let mut r = ready.lock().unwrap();
                            r.1 += 1;
                            // Never suspended, the run ends, and the test fails rather than hangs.
                            HostValue::Bool(r.0 || r.1 > 1_000_000)
                        })),
                    ),
                ]
            })
    };
    let rt = make(ready.clone(), asked.clone());
    let program = rt.program(
        r#"const p = pending("p", 1)
        const d = new Date({ valueOf() { while (!ready()) {} return pending("p", 1000) } })
        return 1"#,
        &psychoscript::ProgramOptions::new(),
    );
    let suspender = program.suspender();
    let outcome = std::thread::scope(|scope| {
        let r = ready.clone();
        let h = scope.spawn(move || {
            while r.lock().unwrap().1 == 0 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            loop {
                match suspender.suspend(None) {
                    Err(e) if !e.running.is_empty() => {
                        std::thread::sleep(std::time::Duration::from_millis(1))
                    }
                    r => return r,
                }
            }
        });
        let outcome = program.run_resumable().unwrap();
        h.join().unwrap().unwrap();
        outcome
    });
    let psychoscript::RunOutcome::Suspended(s) = outcome else {
        panic!("expected a suspended run");
    };
    assert!(asked.lock().unwrap().is_empty());
    let bytes = psychoscript::to_bytes(&s.state);
    ready.lock().unwrap().0 = true;
    let fresh = make(ready.clone(), asked.clone());
    let out = match fresh.resume_bytes(&bytes).unwrap().run_resumable().unwrap() {
        psychoscript::RunOutcome::Done(o) => o,
        psychoscript::RunOutcome::Suspended(_) => panic!("expected an ended run"),
    };
    assert_eq!(out.json().unwrap(), json!(1));
    assert_eq!(*asked.lock().unwrap(), ["new Date"]);
}

// ---------- where labeled parts are in text (`LabeledValue::parts`) ----------

/// Each piece of what `sink` got: its text, and the labels of the part it is (`None` for plain text).
fn pieces(v: &HostValue) -> Vec<(String, Option<Vec<String>>)> {
    let HostValue::Labeled(l) = v else {
        return Vec::new();
    };
    l.pieces()
        .unwrap_or_default()
        .into_iter()
        .map(|(text, labels)| {
            (
                text.to_string_lossy().into_owned(),
                labels.map(|l| names(l).into_iter().map(str::to_owned).collect()),
            )
        })
        .collect()
}

/// Text the program joins from labeled and plain text with `+`, a template, `join` or `concat` says where each
/// labeled part is, in UTF-16 code units; a part that was itself joined from parts is its parts. A host renders it
/// from the pieces without looking for placeholder text.
#[test]
fn joined_text_says_where_its_labeled_parts_are() {
    let (rt, _, sunk, _) = derive_runtime(|_| Ok(Derived::Allow));
    let out = rt.execute(
        r#"const arn = pending("bucket.arn", "ARN")
        const port = pending("db.port", 5432)
        sink(`${arn}/*`)
        sink("db:" + port + "/" + arn)
        sink([arn, "x", known("k", "K")].join("/"))
        sink(["a", "b", "c"].join(secret("sep")))
        sink("pre-".concat(arn, "-", port))
        sink(`${`${arn}-in`}/out`)
        sink(`${pending("empty", "")}é😀${arn}`)
        sink([null, arn, undefined].join("|"))
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    let sunk = sunk.lock().unwrap();
    let p = |t: &str, l: &[&str]| {
        (
            t.to_owned(),
            Some(l.iter().map(|s| (*s).to_owned()).collect()),
        )
    };
    let plain = |t: &str| (t.to_owned(), None);
    assert_eq!(
        pieces(&sunk[0]),
        [p("ARN", &["pending:bucket.arn"]), plain("/*")]
    );
    let HostValue::Labeled(l) = &sunk[0] else {
        panic!()
    };
    assert_eq!(
        l.parts(),
        [psychoscript::LabeledPart {
            start: 0,
            end: 3,
            labels: labels(&["pending:bucket.arn"])
        }]
    );
    assert_eq!(
        pieces(&sunk[1]),
        [
            plain("db:"),
            p("5432", &["pending:db.port"]),
            plain("/"),
            p("ARN", &["pending:bucket.arn"])
        ]
    );
    assert_eq!(
        pieces(&sunk[2]),
        [
            p("ARN", &["pending:bucket.arn"]),
            plain("/x/"),
            p("K", &["from:k"])
        ]
    );
    assert_eq!(
        pieces(&sunk[3]),
        [
            plain("a"),
            p("sep", &["secret:sep"]),
            plain("b"),
            p("sep", &["secret:sep"]),
            plain("c")
        ]
    );
    assert_eq!(
        pieces(&sunk[4]),
        [
            plain("pre-"),
            p("ARN", &["pending:bucket.arn"]),
            plain("-"),
            p("5432", &["pending:db.port"])
        ]
    );
    assert_eq!(
        pieces(&sunk[5]),
        [p("ARN", &["pending:bucket.arn"]), plain("-in/out")]
    );
    // An empty part is a part; the code units of what follows count as JavaScript counts them.
    assert_eq!(
        pieces(&sunk[6]),
        [
            p("", &["pending:empty"]),
            plain("é😀"),
            p("ARN", &["pending:bucket.arn"])
        ]
    );
    let HostValue::Labeled(l) = &sunk[6] else {
        panic!()
    };
    assert_eq!(l.parts()[1].start, 3);
    assert_eq!(
        pieces(&sunk[7]),
        [plain("|"), p("ARN", &["pending:bucket.arn"]), plain("|")]
    );
}

/// Anything else the program does with such text gives text without parts, which carries all the labels, and so does a
/// piece with labels of its own beyond its parts' (read through a labeled object): it is one part.
#[test]
fn other_derivations_give_text_without_parts() {
    let (rt, _, sunk, _) = derive_runtime(|_| Ok(Derived::Allow));
    let out = rt.execute(
        r#"const arn = pending("bucket.arn", "ARN")
        sink(`${arn}/*`.toUpperCase())
        sink(`${arn}/*`.slice(0, 2))
        const o = known("o", { t: `${arn}-x` })
        sink(`${o.t}/z`)
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    let sunk = sunk.lock().unwrap();
    for v in &sunk[..2] {
        let HostValue::Labeled(l) = v else {
            panic!("{v:?}")
        };
        assert!(l.parts().is_empty());
        assert_eq!(names(l.labels()), ["pending:bucket.arn"]);
    }
    assert_eq!(
        pieces(&sunk[2]),
        [
            (
                "ARN-x".to_owned(),
                Some(vec!["from:o".to_owned(), "pending:bucket.arn".to_owned()])
            ),
            ("/z".to_owned(), None)
        ]
    );
}

/// A decision on text sees where its parts are (`Decision::value`): a branch on text with plain text around its
/// parts can be told from one on a part alone, without the source. So can a derivation's inputs.
#[test]
fn a_decision_sees_where_the_parts_of_its_text_are() {
    let values: Arc<Mutex<Vec<Option<HostValue>>>> = Arc::default();
    let v = values.clone();
    let rt = Runtime::make()
        .labels(move |d| {
            v.lock().unwrap().push(d.value());
            Ok(Verdict::Allow)
        })
        .globals(|_| {
            [(
                "pending",
                HostValue::from(HostFunction::new(|args, _| {
                    let name = args[0].as_str().unwrap_or("").to_owned();
                    HostValue::from("P").labeled(labels(&[&format!("pending:{name}")]))
                })),
            )]
        });
    let out = rt.execute(
        r#"const p = pending("x")
        const url = `${p}/*`
        let n = 0
        if (url) n++
        if (p) n++
        const k = p ?? "d"
        return n"#,
    );
    assert_eq!(out.json().unwrap(), json!(2));
    let values = values.lock().unwrap();
    assert_eq!(values.len(), 3);
    let Some(HostValue::Labeled(url)) = &values[0] else {
        panic!("{:?}", values[0])
    };
    assert_eq!(url.parts().len(), 1);
    assert_eq!((url.parts()[0].start, url.parts()[0].end), (0, 1));
    assert_eq!(url.value().as_str(), Some("P/*"));
    let Some(HostValue::Labeled(alone)) = &values[1] else {
        panic!()
    };
    assert!(alone.parts().is_empty());
    assert!(values[2].is_some());
}

/// Text with parts survives a save and a restore with its parts.
#[test]
fn text_with_parts_survives_a_save() {
    let code = r#"const arn = secret("a"); const url = `x-${arn}-y`; return { push() { sink(url); return 1 } }"#;
    let (rt, _, _) = runtime(&[]);
    let (session, top) = rt.session(code, &psychoscript::ProgramOptions::new());
    assert!(top.result.is_ok(), "{:?}", top.result);
    let bytes = psychoscript::to_bytes(&session.save().unwrap());
    let (rt, _, sunk) = runtime(&[]);
    let mut restored = rt
        .restore_session(&psychoscript::from_bytes(&bytes).unwrap())
        .unwrap();
    assert_eq!(restored.call("push", &[]).json().unwrap(), json!(1));
    let sunk = sunk.lock().unwrap();
    assert_eq!(
        pieces(&sunk[0]),
        [
            ("x-".to_owned(), None),
            ("a".to_owned(), Some(vec!["secret:a".to_owned()])),
            ("-y".to_owned(), None)
        ]
    );
}

/// A suspended run's labeled text resumes with its parts; a state whose text has parts out of order, overlapping or
/// past its end, or no text at all, is refused.
#[test]
fn a_state_s_labeled_text_is_checked_where_its_parts_are() {
    let state = suspended(
        r#"const url = `a-${secret("s")}-b`; const n = await tick(); sink(url); return n"#,
    );
    assert_eq!(state.0["format"], json!(7));
    let tick = Tick::default();
    let (sunk, seen): (Sunk, Seen) = Default::default();
    let rt = suspending_runtime(&tick, &sunk, &seen);
    tick.open();
    let resumed = rt.resume(&state).unwrap().run_resumable().unwrap();
    assert!(matches!(resumed, psychoscript::RunOutcome::Done(_)));
    assert_eq!(
        pieces(&sunk.lock().unwrap()[0]),
        [
            ("a-".to_owned(), None),
            ("s".to_owned(), Some(vec!["secret:s".to_owned()])),
            ("-b".to_owned(), None)
        ]
    );
    let is_text =
        |j: &serde_json::Value| j.get(0).and_then(serde_json::Value::as_str) == Some("lt");
    for (what, with) in [
        ("past its end", json!([[2, 40, 1]])),
        ("backwards", json!([[3, 2, 1]])),
        ("overlapping", json!([[2, 3, 1], [2, 3, 1]])),
    ] {
        let mut forged = state.clone();
        assert!(replace_first(&mut forged.0["state"], &is_text, &|j| json!(
            ["lt", j[1], j[2], with]
        )));
        forged.0["header"]["state"] = json!(state_hash(&forged.0["state"]));
        let e = rt.resume(&forged).err().unwrap();
        assert!(e.message.contains("out of place"), "{what}: {}", e.message);
    }
    let mut forged = state.clone();
    assert!(replace_first(&mut forged.0["state"], &is_text, &|j| json!(
        ["lt", 1, j[2], j[3]]
    )));
    forged.0["header"]["state"] = json!(state_hash(&forged.0["state"]));
    let e = rt.resume(&forged).err().unwrap();
    assert!(e.message.contains("no text"), "{}", e.message);
}

/// The first array in `j` that `pick` takes.
fn first_of(
    j: &serde_json::Value,
    pick: &dyn Fn(&serde_json::Value) -> bool,
) -> Option<serde_json::Value> {
    if pick(j) {
        return Some(j.clone());
    }
    match j {
        serde_json::Value::Array(items) => items.iter().find_map(|i| first_of(i, pick)),
        serde_json::Value::Object(map) => map.values().find_map(|v| first_of(v, pick)),
        _ => None,
    }
}

/// Adversarial: a label of joined text that no part of it has (a labeled array's own, a separator nothing was joined
/// with) leaves no text of it plain: such text has no parts, all its labels on the whole.
#[test]
fn joined_text_with_a_label_no_part_has_has_no_parts() {
    let (rt, _, sunk, _) = derive_runtime(|_| Ok(Derived::Allow));
    let out = rt.execute(
        r#"sink(known("arr", ["PLAIN", known("elem", "X")]).join(","))
        sink([known("elem", "ONLY")].join(known("sep", "SEP")))
        sink([known("a", "A"), known("b", "B")].join(known("sep", "-")))
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    let sunk = sunk.lock().unwrap();
    assert_eq!(pieces(&sunk[0]), []);
    assert_eq!(names(&sunk[0].all_labels()), ["from:arr", "from:elem"]);
    assert_eq!(pieces(&sunk[1]), []);
    assert_eq!(names(&sunk[1].all_labels()), ["from:elem", "from:sep"]);
    let p = |t: &str, l: &str| (t.to_owned(), Some(vec![l.to_owned()]));
    assert_eq!(
        pieces(&sunk[2]),
        [p("A", "from:a"), p("-", "from:sep"), p("B", "from:b")]
    );
}

/// Adversarial: text joined many times from the same parted piece would have parts without end, whatever its length
/// (`arr.join("")` of 4,000 copies of 512 empty parts: two million): past `MAX_TEXT_PARTS` (4,096) its labels are on
/// the whole of it, before any part is kept.
#[test]
fn text_keeps_no_more_parts_than_a_bound() {
    let (rt, _, sunk, _) = derive_runtime(|_| Ok(Derived::Allow));
    let rt = rt.limits(psychoscript::Limits {
        max_heap_bytes: Some(1 << 20),
        ..psychoscript::Limits::default()
    });
    let started = std::time::Instant::now();
    let out = rt.execute(
        r#"const e = pending("a", "")
        const t = Array(512).fill(e).join("")
        sink(t)
        sink(Array(4000).fill(t).join(""))
        sink(Array(8).fill(t).join(""))
        sink(Array(9).fill(t).join(""))
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    let sunk = sunk.lock().unwrap();
    let parts = |v: &HostValue| match v {
        HostValue::Labeled(l) => l.parts().len(),
        _ => 0,
    };
    assert_eq!(
        sunk.iter().map(parts).collect::<Vec<_>>(),
        [512, 0, 4096, 0]
    );
    assert!(sunk.iter().all(|v| names(&v.all_labels()) == ["pending:a"]));
}

/// Adversarial: a host adding labels to labeled text with parts leaves it without them, as a label of the whole that
/// no part has leaves no text of it plain; adding labels it has keeps them. A host can't give parts to anything but text.
#[test]
fn labels_a_host_adds_to_text_with_parts_leave_it_without_them() {
    let (rt, _, sunk, _) = derive_runtime(|_| Ok(Derived::Allow));
    let out = rt.execute(r#"sink(`a-${pending("p", "P")}-b`)"#);
    assert!(out.result.is_ok(), "{:?}", out.result);
    let v = sunk.lock().unwrap()[0].clone();
    let parts = |v: &HostValue| match v {
        HostValue::Labeled(l) => l.parts().len(),
        _ => 0,
    };
    assert_eq!(parts(&v), 1);
    assert_eq!(parts(&v.clone().labeled(labels(&["pending:p"]))), 1);
    let more = v.labeled(labels(&["extra"]));
    assert_eq!(parts(&more), 0);
    assert_eq!(names(&more.all_labels()), ["extra", "pending:p"]);
}

/// Adversarial: a state's labeled text is checked against its labels: no labels, a part without labels, a part with a
/// label the text hasn't, parts that leave out a label of the text, and more parts than a run makes are refused.
#[test]
fn a_state_s_labeled_text_is_checked_against_its_labels() {
    let state = suspended(
        r#"const both = secret("t") + secret("s"); const url = `a-${secret("s")}-b`; const n = await tick(); sink(url); sink(both); return n"#,
    );
    let tick = Tick::default();
    let (sunk, seen): (Sunk, Seen) = Default::default();
    let rt = suspending_runtime(&tick, &sunk, &seen);
    let is_text =
        |j: &serde_json::Value| j.get(0).and_then(serde_json::Value::as_str) == Some("lt");
    // The sets are the empty one, each label's, and their union (two labels, or the two sets it joins).
    let sets = state.0["state"]["labels"]["sets"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(sets.len(), 4);
    let find =
        |pick: &dyn Fn(&serde_json::Value) -> bool| sets.iter().position(pick).unwrap() as u64;
    let set = find(&|s| *s == json!(["secret:s"]));
    let other = find(&|s| *s == json!(["secret:t"]));
    let union = find(&|s| s.as_array().is_some_and(|p| p.len() == 2));
    let many: Vec<serde_json::Value> = (0..4097).map(|_| json!([0, 0, set])).collect();
    for (what, outer, with, expect) in [
        (
            "no labels",
            json!(0),
            json!([[0, 1, set]]),
            "don't carry its labels",
        ),
        (
            "a part without labels",
            json!(set),
            json!([[0, 1, 0]]),
            "don't carry its labels",
        ),
        (
            "a part's own label",
            json!(set),
            json!([[0, 1, other]]),
            "don't carry its labels",
        ),
        (
            "a label no part has",
            json!(union),
            json!([[0, 1, set]]),
            "don't carry its labels",
        ),
        (
            "too many parts",
            json!(set),
            json!(many),
            "more parts than a run makes",
        ),
    ] {
        let mut forged = state.clone();
        assert!(replace_first(&mut forged.0["state"], &is_text, &|j| json!(
            ["lt", j[1], outer, with]
        )));
        forged.0["header"]["state"] = json!(state_hash(&forged.0["state"]));
        let e = rt.resume(&forged).err().unwrap();
        assert!(e.message.contains(expect), "{what}: {}", e.message);
    }
}

/// Adversarial: a saved labeled host value's parts (an argument of a call in flight) are checked as labeled text's
/// are: in order, apart and inside its text, each with labels of the text's, together all of them, and on text only.
#[test]
fn a_state_s_labeled_host_value_is_checked_where_its_parts_are() {
    let state =
        suspended(r#"const url = `a-${secret("s")}-b`; const n = await tick(url); return n"#);
    let tick = Tick::default();
    let (sunk, seen): (Sunk, Seen) = Default::default();
    let rt = suspending_runtime(&tick, &sunk, &seen);
    let is_lab = |j: &serde_json::Value| {
        j.get(0).and_then(serde_json::Value::as_str) == Some("lab") && j.get(2).is_some()
    };
    assert_eq!(
        first_of(&state.0["state"], &is_lab),
        Some(json!(["lab", ["secret:s"], [[2, 3, ["secret:s"]]]]))
    );
    let s = || json!(["secret:s"]);
    let many: Vec<serde_json::Value> = (0..4097).map(|_| json!([2, 2, s()])).collect();
    for (what, outer, with, expect) in [
        ("backwards", s(), json!([[3, 2, s()]]), "out of place"),
        ("past its end", s(), json!([[2, 40, s()]]), "out of place"),
        (
            "overlapping",
            s(),
            json!([[2, 3, s()], [2, 3, s()]]),
            "out of place",
        ),
        (
            "unsorted",
            s(),
            json!([[3, 4, s()], [0, 1, s()]]),
            "out of place",
        ),
        (
            "a part without labels",
            s(),
            json!([[2, 3, []]]),
            "aren't its text's",
        ),
        (
            "a part's own label",
            s(),
            json!([[2, 3, ["secret:t"]]]),
            "aren't its text's",
        ),
        (
            "a label no part has",
            json!(["secret:s", "secret:t"]),
            json!([[2, 3, s()]]),
            "don't carry its labels",
        ),
        ("not a list", s(), json!({ "a": 1 }), "not a list"),
        (
            "too many parts",
            s(),
            json!(many),
            "more parts than a run makes",
        ),
    ] {
        let mut forged = state.clone();
        assert!(replace_first(&mut forged.0["state"], &is_lab, &|_| json!(
            ["lab", outer, with]
        )));
        forged.0["header"]["state"] = json!(state_hash(&forged.0["state"]));
        let e = rt.resume(&forged).err().unwrap();
        assert!(e.message.contains(expect), "{what}: {}", e.message);
    }
    // Parts on a value that isn't text: the value after the labels is `true`.
    let is_hv = |j: &serde_json::Value| {
        j.get(0).and_then(serde_json::Value::as_str) == Some("hv") && j.get(1).is_some_and(is_lab)
    };
    let mut forged = state.clone();
    assert!(replace_first(&mut forged.0["state"], &is_hv, &|j| {
        let mut j = j.clone();
        j[2] = json!(true);
        j
    }));
    forged.0["header"]["state"] = json!(state_hash(&forged.0["state"]));
    let e = rt.resume(&forged).err().unwrap();
    assert!(e.message.contains("isn't text"), "{}", e.message);
}

// ---------- what made a decision's value (`Decision::origin`) ----------

/// A decision's origin, as `(op, inputs as JSON)`.
type Made = Option<(String, serde_json::Value)>;

/// Each decision's origin, from a runtime whose derivations of `pending:` and `secret:` values ask and are allowed.
fn origins(code: &str) -> Vec<Made> {
    let seen: Arc<Mutex<Vec<Made>>> = Arc::default();
    let s = seen.clone();
    let (rt, _, _, _) = derive_runtime(|_| Ok(Derived::Allow));
    let rt = rt.labels(move |d| {
        s.lock().unwrap().push(d.origin().map(|o| {
            let inputs: Vec<serde_json::Value> = o.inputs.iter().map(derived_json).collect();
            (o.op, json!(inputs))
        }));
        Ok(Verdict::Allow)
    });
    let out = rt.execute(code);
    assert!(out.result.is_ok(), "{:?}", out.result);
    let seen = seen.lock().unwrap();
    seen.clone()
}

/// A decision on a value an allowed derivation made says what made it: the comparison and its operands, also when
/// it was made on one line and branched on later; a built-in's; a comparison fused with its jump. A value the
/// program got as it is, one the host gave, or one with no picked label says nothing.
#[test]
fn a_decision_says_what_made_its_value() {
    let l = |v: serde_json::Value| json!(["labeled", v]);
    let got = origins(
        r#"const x = pending("x", "X")
        const n = pending("n", 50)
        if (x !== null) {}
        const typed = typeof x === "string"
        let i = 0
        i++
        if (typed) {}
        if (x.startsWith("X")) {}
        if (n < 10) {}
        if (n > 1 && x) {}
        if (x) {}
        if (known("k", 1) === 1) {}
        "#,
    );
    assert_eq!(
        got,
        [
            Some(("!==".to_owned(), json!([l(json!("X")), null]))),
            Some(("===".to_owned(), json!([l(json!("string")), "string"]))),
            Some((
                "String.prototype.startsWith".to_owned(),
                json!([l(json!("X")), "X"])
            )),
            Some(("<".to_owned(), json!([l(json!(50)), 10]))),
            Some((">".to_owned(), json!([l(json!(50)), 1]))),
            None,
            None,
            None,
        ]
    );
}

/// What made a value is one step: a value made from a derived one says what made it, not what made that, so a chain
/// of derivations keeps nothing of the values before it alive.
#[test]
fn an_origin_is_one_step() {
    let l = |v: serde_json::Value| json!(["labeled", v]);
    let got = origins(
        r#"const n = pending("n", 3)
        let b = n > 0
        for (let i = 0; i < 1000; i++) b = !b
        if (b) {}
        "#,
    );
    assert_eq!(got, [Some(("!".to_owned(), json!([l(json!(false))])))]);
}

/// What made a value survives a save and a restore, and a state whose origin takes a labeled value is refused.
#[test]
fn an_origin_survives_a_save_and_is_checked_on_restore() {
    let code = r#"const n = pending("n", 3); const big = n > 1; return { check() { if (big) return 1; return 0 } }"#;
    let (rt, _, _, _) = derive_runtime(|_| Ok(Derived::Allow));
    let (session, top) = rt.session(code, &psychoscript::ProgramOptions::new());
    assert!(top.result.is_ok(), "{:?}", top.result);
    let state = session.save().unwrap();
    let bytes = psychoscript::to_bytes(&state);
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let s = seen.clone();
    let (rt, _, _, _) = derive_runtime(|_| Ok(Derived::Allow));
    let rt = rt.labels(move |d| {
        s.lock().unwrap().push(d.origin().map(|o| o.op));
        Ok(Verdict::Allow)
    });
    let mut restored = rt
        .restore_session(&psychoscript::from_bytes(&bytes).unwrap())
        .unwrap();
    assert_eq!(restored.call("check", &[]).json().unwrap(), json!(1));
    assert_eq!(*seen.lock().unwrap(), [Some(">".to_owned())]);
    // An input that is a labeled value: refused.
    let mut forged = state.clone();
    let is_from =
        |j: &serde_json::Value| j.get(0).and_then(serde_json::Value::as_str) == Some("lf");
    assert!(replace_first(&mut forged.0["state"], &is_from, &|j| {
        let mut j = j.clone();
        let me = j[1].clone();
        j[4][0][0] = if me.as_str().is_some_and(|s| s.starts_with('l')) {
            me
        } else {
            json!("l0")
        };
        j
    }));
    forged.0["header"]["state"] = json!(state_hash(&forged.0["state"]));
    assert!(rt.restore_session(&forged).is_err());
}

/// Adversarial: a derived labeled object stored in another is contained as a labeled one is, so storing what holds it
/// back into it is refused as a circular value, from a `slice`, a `filter` or a `JSON.parse` too.
#[test]
fn a_derived_labeled_object_makes_no_cycle() {
    let (rt, _, _, asked) = derive_runtime(|_| Ok(Derived::Allow));
    for (code, op) in [
        (
            r#"const a = pending("x", [1, 2]).slice(); const b = [a]; a.push(b)"#,
            "Array.prototype.slice",
        ),
        (
            r#"const a = pending("x", [1, 2]).filter(() => true); const b = [a]; a.push(b)"#,
            "Array.prototype.filter",
        ),
        (
            r#"const o = JSON.parse(pending("raw", '{"k":1}')); const b = [o]; o.k2 = b"#,
            "JSON.parse",
        ),
        (
            r#"const a = pending("x", [1, 2]).slice(); const b = { a }; a[0] = b"#,
            "Array.prototype.slice",
        ),
    ] {
        asked.lock().unwrap().clear();
        let out = rt.execute(&format!(
            "try {{ {code}; return 'stored' }} catch (e) {{ return String(e.message) }}"
        ));
        let msg = format!("{:?}", out.result.unwrap());
        assert!(msg.contains("contains a circular value"), "{code}: {msg}");
        // The object was derived, and remembers it.
        assert!(asked.lock().unwrap().iter().any(|a| a.0 == op), "{code}");
    }
}

/// Adversarial: a state's derived value without labels is refused.
#[test]
fn a_state_s_derived_value_has_labels() {
    let code = r#"const n = pending("n", 3); const big = n > 1; return { check() { if (big) return 1; return 0 } }"#;
    let (rt, _, _, _) = derive_runtime(|_| Ok(Derived::Allow));
    let (session, top) = rt.session(code, &psychoscript::ProgramOptions::new());
    assert!(top.result.is_ok(), "{:?}", top.result);
    let state = session.save().unwrap();
    assert_eq!(state.0["format"], json!(7));
    let is_from =
        |j: &serde_json::Value| j.get(0).and_then(serde_json::Value::as_str) == Some("lf");
    let mut forged = state.clone();
    assert!(replace_first(&mut forged.0["state"], &is_from, &|j| {
        let mut j = j.clone();
        j[2] = json!(0);
        j
    }));
    forged.0["header"]["state"] = json!(state_hash(&forged.0["state"]));
    let e = rt.restore_session(&forged).err().unwrap();
    assert!(e.message.contains("no labels"), "{}", e.message);
}

/// What a host function got: its own labels (not those of what it holds) and the value without labels, as JSON.
fn own(code: &str) -> Vec<(Vec<String>, serde_json::Value)> {
    let (rt, seen, sunk) = runtime(&[]);
    let out = rt.execute(code);
    assert!(out.result.is_ok(), "{:?}", out.result);
    assert!(
        seen.lock().unwrap().is_empty(),
        "{:?}",
        seen.lock().unwrap()
    );
    sunk.lock()
        .unwrap()
        .iter()
        .map(|v| {
            let own = v
                .labels()
                .map(|l| l.iter().map(|l| l.as_str().to_owned()).collect())
                .unwrap_or_default();
            let plain = v.clone().declassify(|_| true);
            (own, plain.to_json().unwrap_or(serde_json::Value::Null))
        })
        .collect()
}

/// An object spread of a labeled value makes an object of it: the object carries the value's labels, as
/// `Object.keys` labels the array it makes, also when the value has nothing to copy (a labeled object without own
/// properties, a host-items object whose names are the host's, null). So does the rest of a destructuring.
#[test]
fn a_spread_of_a_labeled_value_makes_a_labeled_object() {
    let r = || vec!["from:r".to_owned()];
    assert_eq!(
        own(
            r#"sink({ ...known("r", { a: 1 }) }); sink({ ...known("r", {}) }); sink({ ...known("r", null) })"#
        ),
        [(r(), json!({ "a": 1 })), (r(), json!({})), (r(), json!({}))]
    );
    assert_eq!(
        own(r#"sink({ ...secret("ab") })"#),
        [(vec!["secret:ab".to_owned()], json!({ "0": "a", "1": "b" }))]
    );
    assert_eq!(
        own(
            r#"const { a, ...rest } = known("r", { a: 1, b: 2 }); sink(rest); const { ...none } = known("r", {}); sink(none)"#
        ),
        [(r(), json!({ "b": 2 })), (r(), json!({}))]
    );
    // Spreads of two values carry the labels of both; a plain spread after a labeled one keeps them.
    assert_eq!(
        own(r#"sink({ ...known("r", { a: 1 }), ...known("s", { b: 2 }), ...{ c: 3 } })"#),
        [(
            vec!["from:r".to_owned(), "from:s".to_owned()],
            json!({ "a": 1, "b": 2, "c": 3 })
        )]
    );
    // The rest of a literal defines on the object as it would: fields, computed keys, accessors, methods whose
    // `super` is the object's prototype, a key a program `toString` converts. A data member read of it carries its
    // labels (a getter gives what it returns), so the list does, and calling a method of it asks first, as for any
    // labeled object.
    let (sunk, seen, result) = sinks(
        &[],
        r#"const k = "e"
        const o = {
          ...known("r", {}),
          b: 2,
          [k]: 5,
          get c() { return 3 },
          set c(v) {},
          get [k + "g"]() { return 6 },
          m() { return super.hasOwnProperty("b") },
          [{ toString() { return "t" } }]: 7,
        }
        sink([o.b, o.c, o.e, o.eg, o.m(), o.t, Object.keys(o)])"#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        sunk,
        [(
            json!([2, 3, 5, 6, true, 7, ["b", "e", "c", "eg", "m", "t"]]),
            r()
        )]
    );
    assert_eq!(seen, [(DecisionKind::Callee, r())]);
}

/// A spread of a labeled value that isn't the first in its literal, and one whose result decides, still asks as a
/// labeled object does; spreading a plain value makes a plain object, as before.
#[test]
fn a_labeled_spread_s_object_decides_as_a_labeled_value() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"const o = { a: 0, ...known("r", { b: 1 }) }; if (o) sink(o); sink({ ...{ x: 1 } })"#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(seen, [(DecisionKind::Branch, vec!["from:r".to_owned()])]);
    assert_eq!(
        sunk[0],
        (json!({ "a": 0, "b": 1 }), vec!["from:r".to_owned()])
    );
    assert_eq!(sunk[1], (json!({ "x": 1 }), vec![]));
}

/// An error message formatted for a labeled value must not leave a label fault latched: the next unrelated built-in
/// or host call goes on as before.
#[test]
fn a_diagnostic_error_on_a_labeled_value_does_not_poison_a_later_built_in() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"
        try { class E extends known("x", 1) {} } catch (e) { sink(e.message) }
        sink("after".toUpperCase())
        sink(known("m", 2))
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        sunk[0],
        (
            json!("Class extends value a number is not a constructor or null."),
            vec![]
        )
    );
    assert_eq!(sunk[1], (json!("AFTER"), vec![]));
    assert_eq!(sunk[2], (json!(2), vec!["from:m".to_owned()]));
    assert!(seen.is_empty(), "{seen:?}");
}

/// `super` reads through a labeled receiver: a prototype method or data member carries only a labeled key's
/// labels (a `super` call asks no spurious `Callee`), a program getter is called with the labeled receiver as
/// `this`, and a companion accessor carries the receiver's labels too.
#[test]
fn a_super_read_on_a_labeled_receiver_keeps_key_labels_and_passes_labeled_this() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"
        class A {
          get g() { return this.x }
          m() { return 1 }
        }
        A.prototype.x = 5
        class B extends A {
          data() { return super.x }
          keyed(k) { return super[k] }
          getG() { return super.g }
          callM() { return super.m() }
        }
        class Err extends Error {}
        Object.defineProperty(Err.prototype, "size", Object.getOwnPropertyDescriptor(Map.prototype, "size"))
        class Err2 extends Err {
          s() { return super.size }
          sk(k) { return super[k] }
        }
        const recv = known("r", Object.create(B.prototype))
        recv.x = 7
        sink(B.prototype.data.call(recv))
        sink(B.prototype.keyed.call(recv, known("k", "x")))
        sink(B.prototype.getG.call(recv))
        sink(B.prototype.callM.call(recv))
        const inner = new Map()
        inner.set("a", 1)
        const map = known("r", inner)
        sink(Err2.prototype.s.call(map))
        sink(Err2.prototype.sk.call(map, known("k", "size")))
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(sunk[0], (json!(5), vec![]));
    assert_eq!(sunk[1], (json!(5), vec!["from:k".to_owned()]));
    assert_eq!(sunk[2], (json!(7), vec!["from:r".to_owned()]));
    assert_eq!(sunk[3], (json!(1), vec![]));
    assert_eq!(sunk[4], (json!(1), vec!["from:r".to_owned()]));
    assert_eq!(
        sunk[5],
        (json!(1), vec!["from:k".to_owned(), "from:r".to_owned()])
    );
    assert_eq!(
        seen,
        [
            (DecisionKind::Key, vec!["from:k".to_owned()]),
            (DecisionKind::Key, vec!["from:k".to_owned()])
        ]
    );
}

/// `super` writes through a labeled receiver reach its object, computed keys still decide `Key`, and a `super`
/// setter is called with the labeled receiver as `this`.
#[test]
fn a_super_write_on_a_labeled_receiver_reaches_its_object() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"
        class A {}
        Object.defineProperty(A.prototype, "s", {
          set(v) { sink(this.marker); sink(v) }
        })
        class B extends A {
          setX(v) { super.x = v }
          setK(k, v) { super[k] = v }
          setS(v) { super.s = v }
        }
        const recv = known("r", Object.create(B.prototype))
        recv.marker = "m"
        B.prototype.setX.call(recv, known("v", 3))
        B.prototype.setK.call(recv, known("k", "y"), known("w", 9))
        B.prototype.setS.call(recv, known("z", 1))
        sink(recv.x)
        sink(recv.y)
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(sunk[0], (json!("m"), vec!["from:r".to_owned()]));
    assert_eq!(sunk[1], (json!(1), vec!["from:z".to_owned()]));
    assert_eq!(
        sunk[2],
        (json!(3), vec!["from:r".to_owned(), "from:v".to_owned()])
    );
    assert_eq!(
        sunk[3],
        (json!(9), vec!["from:r".to_owned(), "from:w".to_owned()])
    );
    assert_eq!(seen, [(DecisionKind::Key, vec!["from:k".to_owned()])]);
}

/// Constructor returns see through labels: a labeled object is returned with its labels, while labeled
/// `undefined` or a non-object falls back to `this` with its labels too; a labeled primitive from a derived
/// constructor is still refused.
#[test]
fn a_constructor_return_sees_through_labels() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"
        class Plain { constructor() { this.a = 1 } }
        class BaseObj { constructor() { this.a = 1; return known("b", { b: 2 }) } }
        class BaseUndef { constructor() { this.a = 1; return known("u", undefined) } }
        class BasePrim { constructor() { this.a = 1; return known("p", 5) } }
        class DerivedObj extends Plain {
          constructor() { super(); return known("d", { d: 3 }) }
        }
        class DerivedUndef extends Plain {
          constructor() { super(); return known("u", undefined) }
        }
        class DerivedFromBase extends BaseObj {
          constructor() { super(); return known("u", undefined) }
        }
        class DerivedPrim extends Plain {
          constructor() { super(); return known("p", 5) }
        }
        class DerivedEarly extends Plain {
          constructor() { return known("u", undefined) }
        }
        sink(new BaseObj())
        sink(new BaseUndef())
        sink(new BasePrim())
        sink(new DerivedObj())
        sink(new DerivedUndef())
        sink(new DerivedFromBase())
        try { new DerivedPrim() } catch (e) { sink(e.message) }
        try { new DerivedEarly() } catch (e) { sink(e.message) }
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(sunk[0], (json!({ "b": 2 }), vec!["from:b".to_owned()]));
    assert_eq!(sunk[1], (json!({ "a": 1 }), vec!["from:u".to_owned()]));
    assert_eq!(sunk[2], (json!({ "a": 1 }), vec!["from:p".to_owned()]));
    assert_eq!(sunk[3], (json!({ "d": 3 }), vec!["from:d".to_owned()]));
    assert_eq!(sunk[4], (json!({ "a": 1 }), vec!["from:u".to_owned()]));
    assert_eq!(
        sunk[5],
        (
            json!({ "b": 2 }),
            vec!["from:b".to_owned(), "from:u".to_owned()]
        )
    );
    assert_eq!(
        sunk[6],
        (
            json!("Derived constructors may only return object or undefined"),
            vec![]
        )
    );
    assert_eq!(
        sunk[7],
        (
            json!(
                "Must call super constructor in derived class before accessing 'this' or returning from derived constructor"
            ),
            vec![]
        )
    );
    assert!(seen.is_empty(), "{seen:?}");
}

/// A class may extend a labeled constructor, asking `Callee` for it and carrying its labels on the class made;
/// a labeled `null` is refused as plain `null` is, and a labeled non-constructor is described without leaving a
/// label fault behind.
#[test]
fn a_class_extends_a_labeled_constructor_and_refuses_labeled_null_as_plain_null() {
    let (sunk, seen, result) = lab_sinks(
        &[],
        r#"
        const C = lab(class { constructor() { this.a = 1 } })
        class D extends C { constructor() { super(); this.b = 2 } }
        const d = new D()
        sink(d.a + d.b)
        try { class E extends lab(null) {} } catch (e) { sink(e.message) }
        try { class F extends lab(1) {} } catch (e) { sink(e.message) }
        sink("after".toUpperCase())
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(sunk[0], (json!(3), vec![]));
    assert_eq!(
        sunk[1],
        (json!("Classes extending null are not supported."), vec![])
    );
    assert_eq!(
        sunk[2],
        (
            json!("Class extends value a number is not a constructor or null."),
            vec![]
        )
    );
    assert_eq!(sunk[3], (json!("AFTER"), vec![]));
    assert_eq!(
        seen,
        [
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()])
        ]
    );
}

/// Extending a labeled constructor asks `Callee` before the class is made: a refused call throws at `extends`
/// and the class is never built.
#[test]
fn a_class_extending_a_labeled_constructor_asks_and_stops_when_callee_is_refused() {
    let (sunk, seen, result) = lab_sinks(
        &["from:lab"],
        r#"
        let built = false
        try {
          class D extends lab(class {}) { x = 1 }
          built = true
        } catch (e) { sink(e.message) }
        sink(built)
        sink("after".toUpperCase())
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(sunk[0], (json!("Callee on from:lab"), vec![]));
    assert_eq!(sunk[1], (json!(false), vec![]));
    assert_eq!(sunk[2], (json!("AFTER"), vec![]));
    assert_eq!(seen, [(DecisionKind::Callee, vec!["from:lab".to_owned()])]);
}

/// A class extending a labeled constructor carries its labels on itself, its prototype chain and its static
/// initializer's `this`, and its static/instance members, computed class name and Error parent all work.
#[test]
fn a_class_extends_a_labeled_constructor_with_members_and_computed_name() {
    let (sunk, seen, result) = lab_sinks(
        &[],
        r#"
        const C = lab(class { static s = "c" })
        class D extends C {
          static s2 = this.s;
          static m() { return 7 }
          x = 2;
          ["k"] = 3;
        }
        const d = new D()
        sink(d.x + d.k)
        sink(D.s)
        sink(Object.getPrototypeOf(D).s)
        sink(D.s2)
        sink(D.m())
        const name = "Named"
        const o = { [name]: class extends C {} }
        sink(o.Named.name)
        class Err extends lab(Error) {}
        const e = new Err("boom")
        sink(e instanceof Error)
        sink(e.message)
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(sunk[0], (json!(5), vec![]));
    assert_eq!(sunk[1], (json!("c"), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[2], (json!("c"), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[3], (json!("c"), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[4], (json!(7), vec![]));
    assert_eq!(sunk[5], (json!("Named"), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[6], (json!(true), vec![]));
    assert_eq!(sunk[7], (json!("boom"), vec![]));
    assert_eq!(
        seen,
        [
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()])
        ]
    );
}

/// A derived class whose base constructor returns a labeled object defines all its instance fields on it, and
/// reads through a labeled `this` in a field initializer carry its labels.
#[test]
fn a_derived_class_defines_fields_on_a_labeled_base_object() {
    let (sunk, seen, result) = lab_sinks(
        &[],
        r#"
        class P { constructor() { return lab({ p: 1 }) } }
        class D extends P {
          x = 1;
          ["k"] = 2;
          h = this.p;
        }
        const d = new D()
        sink(Object.keys(d))
        sink(d.x)
        sink(d.k)
        sink(d.h)
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        sunk[0],
        (json!(["p", "x", "k", "h"]), vec!["from:lab".to_owned()])
    );
    assert_eq!(sunk[1], (json!(1), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[2], (json!(2), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[3], (json!(1), vec!["from:lab".to_owned()]));
    assert!(seen.is_empty(), "{seen:?}");
}

/// A diagnostic `describe_value` makes of a labeled value must not leave a label fault latched: the next
/// unrelated built-in goes on as before.
#[test]
fn a_diagnostic_on_a_labeled_value_does_not_poison_a_later_built_in() {
    let (sunk, seen, result) = lab_sinks(
        &[],
        r#"
        try { Object.defineProperty({}, "x", { get: lab(1) }) } catch (e) { sink(e.message) }
        sink("after".toUpperCase())
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        sunk[0],
        (json!("Getter must be a function: a number"), vec![])
    );
    assert_eq!(sunk[1], (json!("AFTER"), vec![]));
    assert!(seen.is_empty(), "{seen:?}");
}

/// A class extending a labeled constructor stores its labeled constructor on its prototype: `D.prototype.constructor`
/// carries the base's labels, so `new d.constructor()`, `class E extends d.constructor` and reads through them ask
/// `Callee` and keep the labels.
#[test]
fn a_class_extending_a_labeled_constructor_labels_its_prototype_constructor() {
    let (sunk, seen, result) = lab_sinks(
        &[],
        r#"
        const C = lab(class { static secret = "S" });
        class D extends C {}
        const d = new D();
        new d.constructor();
        class E extends d.constructor {}
        sink(d.constructor.secret);
        sink(Object.getPrototypeOf(d.constructor).secret);
        sink(new E().constructor.secret);
        sink(E.secret);
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(sunk[0], (json!("S"), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[1], (json!("S"), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[2], (json!("S"), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[3], (json!("S"), vec!["from:lab".to_owned()]));
    assert_eq!(
        seen,
        [
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
        ]
    );
}

/// An instance of a class extending a labeled constructor still shows its class name in `console.log`.
#[test]
fn an_instance_of_a_class_extending_a_labeled_constructor_shows_its_class_name() {
    let (rt, _, _) = lab_runtime(&[]);
    let out = rt.execute(
        r#"
        const C = lab(class {});
        class D extends C {}
        console.log(new D());
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    assert_eq!(out.log_lines(), ["D {}"]);
}

/// `super` in static methods and static initializers of a class extending a labeled constructor keeps the class's
/// labels: `super.secret`, `super.sm()`, `super.ts()` (labeled `this`) and `super.x = 1` through a labeled home.
#[test]
fn a_static_super_of_a_class_extending_a_labeled_constructor_keeps_home_labels() {
    let (sunk, seen, result) = lab_sinks(
        &[],
        r#"
        const C = lab(class {
          static secret = "S";
          static sm() { return "METHOD_SECRET" }
          static ts() { return this.secret }
          static get g() { return this.secret }
        });
        class D extends C {
          static g = super.secret;
          static read() { return super.secret }
          static call() { return super.sm() }
          static callThis() { return super.ts() }
          static readG() { return super.g }
          static write() { super.x = 1; return this.x }
        }
        const detached = D.read;
        sink(C.sm());
        sink(C.ts());
        sink(C.g);
        sink(D.g);
        sink(D.read());
        sink(D.call());
        sink(D.callThis());
        sink(D.write());
        sink(D.x);
        sink(detached());
        sink(D.readG());
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(sunk[0], (json!("METHOD_SECRET"), vec![]));
    assert_eq!(sunk[1], (json!("S"), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[2], (json!("S"), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[3], (json!("S"), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[4], (json!("S"), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[5], (json!("METHOD_SECRET"), vec![]));
    assert_eq!(sunk[6], (json!("S"), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[7], (json!(1), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[8], (json!(1), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[9], (json!("S"), vec!["from:lab".to_owned()]));
    assert_eq!(sunk[10], (json!("S"), vec!["from:lab".to_owned()]));
    assert_eq!(
        seen,
        [
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
            (DecisionKind::Callee, vec!["from:lab".to_owned()]),
        ]
    );
}

/// `HostCtx::type_of` reads a labeled value as its value and leaves no label fault: a built-in after it goes on as
/// before.
#[test]
fn host_type_of_reads_a_labeled_value_without_poisoning_a_later_built_in() {
    let rt = Runtime::make()
        .labels(|_: &Decision<'_>| Ok(Verdict::Allow))
        .globals(|_| {
            [
                (
                    "known",
                    HostValue::from(HostFunction::new(|args, _| {
                        let name = args[0].as_str().unwrap_or("").to_owned();
                        args.get(1)
                            .cloned()
                            .unwrap_or_default()
                            .labeled(labels(&[&format!("from:{name}")]))
                    })),
                ),
                (
                    "typeOf",
                    HostValue::from(HostFunction::direct(|ctx, args| {
                        Ok(ctx.string(ctx.type_of(args.get(0))))
                    })),
                ),
            ]
        });
    let out = rt.execute(
        r#"
        const t = typeOf(known("s", 123))
        return [t, "after".toUpperCase()]
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    assert_eq!(out.json().unwrap(), json!(["number", "AFTER"]));
}

/// A class's labeled static `name` makes `quiet_string` fail closed without leaving a label signal behind: the thrown
/// error and the next built-in go on as before.
#[test]
fn a_labeled_static_class_name_is_quiet_string_without_a_stale_signal() {
    let (sunk, seen, result) = lab_sinks(
        &[],
        r#"
        class C {}
        Object.defineProperty(C, "name", { value: known("n", 5) })
        try { C() } catch (e) { sink(e.message) }
        sink("after".toUpperCase())
        sink(known("m", 2))
        "#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        sunk[0],
        (
            json!("Class constructor  cannot be invoked without 'new'"),
            vec![]
        )
    );
    assert_eq!(sunk[1], (json!("AFTER"), vec![]));
    assert_eq!(sunk[2], (json!(2), vec!["from:m".to_owned()]));
    assert!(seen.is_empty(), "{seen:?}");
}
