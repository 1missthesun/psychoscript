//! Value labels (Rust only, the `labels` feature, `Runtime::labels`): propagation, the control-flow hook, and
//! snapshots.
#![cfg(feature = "labels")]
#![expect(clippy::unwrap_used, reason = "tests")]

use std::sync::{Arc, Mutex};

use psychoscript::{
    Decision, DecisionKind, Failure, HostFunction, HostValue, Label, Labels, Runtime, Verdict,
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
