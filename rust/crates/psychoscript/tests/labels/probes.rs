//! The review's adversarial probes of PR #322 (`probes.txt`) as a regression test: each program runs with a hook
//! that allows every decision, and how its values reach `sink` must stay the verdict it is listed with.
//!
//! - `labeled`: everything `sink` got carries labels.
//! - `unlabeled-after-ask`: `sink` got a value without labels, after the hook was asked about one.
//! - `no-sink`: nothing reached `sink`, and the run may have asked the hook.
//! - `threw`: the run failed before anything reached `sink`: a feature PsychoScript lacks, or a labeled value where
//!   it isn't taken.
//! - `plain`: `sink` got a value without labels with no decision asked, rightly: nothing labeled made it (or the host
//!   declassified it).
//! - `gap-throw`, `gap-write`, `gap-destructure`: the same, wrongly: the flows `rust/LABELS.md` lists as not asked yet,
//!   a throw a labeled operand causes, a write through a labeled reference, and destructuring past a labeled array's
//!   end.

use std::sync::{Arc, Mutex};

use psychoscript::{Decision, Derived, HostFunction, HostValue, Labels, Runtime, Verdict};

type Asked = Arc<Mutex<usize>>;
type Sunk = Arc<Mutex<Vec<HostValue>>>;

fn labels(names: &[&str]) -> Labels {
    Labels::new(names.iter().copied())
}

/// The probes' runtime: `secret(name)` is the text `name` labeled `secret:name`, `known(name, value)` the value
/// labeled `from:name`, `deep()` an object with labeled values inside, `plain(v)` the value declassified, `tick()` an
/// asynchronous 1, and `sink(x)` keeps what it got. The hook counts the decisions and allows them. With `derive`, every
/// derivation of a labeled value asks the derivation hook too, which allows it.
fn runtime(derive: bool) -> (Runtime, Asked, Sunk) {
    let asked: Asked = Arc::default();
    let sunk: Sunk = Arc::default();
    let (a, k) = (asked.clone(), sunk.clone());
    let rt = Runtime::make()
        .labels(move |_: &Decision<'_>| {
            *a.lock().unwrap() += 1;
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
                    "deep",
                    HostValue::from(HostFunction::new(|_, _| {
                        HostValue::Object(vec![
                            (
                                "a".into(),
                                HostValue::from("A").labeled(labels(&["secret:deep.a"])),
                            ),
                            (
                                "list".into(),
                                HostValue::array([
                                    HostValue::from(1.0).labeled(labels(&["secret:deep.list0"])),
                                    HostValue::from(2.0),
                                ]),
                            ),
                        ])
                    })),
                ),
                (
                    "plain",
                    HostValue::from(HostFunction::new(|args, _| {
                        args.into_iter()
                            .next()
                            .unwrap_or_default()
                            .declassify(|_| true)
                    })),
                ),
                (
                    "tick",
                    HostValue::from(
                        HostFunction::new_async(|_, _| async { Ok(HostValue::from(1.0)) })
                            .idempotent(),
                    ),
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
    let rt = match derive {
        true => rt.derivations(|_| true, |_| Ok(Derived::Allow)),
        false => rt,
    };
    (rt, asked, sunk)
}

/// How `code`'s values reached `sink`: `leaked` for a value without labels and no decision asked.
fn verdict(code: &str, derive: bool) -> &'static str {
    let (rt, asked, sunk) = runtime(derive);
    let failed = rt.execute(code).result.is_err();
    let sunk = sunk.lock().unwrap();
    let asked = *asked.lock().unwrap() > 0;
    let unlabeled = sunk.iter().any(|v| v.all_labels().is_empty());
    match (failed, unlabeled, asked) {
        (true, _, _) if sunk.is_empty() => "threw",
        (_, true, false) => "leaked",
        (_, true, true) => "unlabeled-after-ask",
        (_, false, _) if sunk.is_empty() => "no-sink",
        _ => "labeled",
    }
}

#[test]
fn the_review_probes_keep_their_verdicts() {
    probes_keep_their_verdicts(false);
}

/// With every derivation asked about and allowed (`Runtime::derivations`), every probe ends as it does without.
#[test]
fn the_review_probes_keep_their_verdicts_with_every_derivation_asked() {
    probes_keep_their_verdicts(true);
}

fn probes_keep_their_verdicts(derive: bool) {
    let mut changed = Vec::new();
    let mut count = 0;
    for line in include_str!("probes.txt").lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (listed, code) = line.split_once('\t').unwrap();
        let want = match listed {
            "plain" | "gap-throw" | "gap-write" | "gap-destructure" => "leaked",
            v => v,
        };
        let got = verdict(code, derive);
        if got != want {
            changed.push(format!("{listed} is now {got}: {code}"));
        }
        count += 1;
    }
    assert!(count > 300, "{count} probes");
    assert!(
        changed.is_empty(),
        "{} of {count} probes changed:\n{}",
        changed.len(),
        changed.join("\n")
    );
}
