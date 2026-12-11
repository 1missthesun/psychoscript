//! The language layer on its own: host functions, namespaces, failures, per-run state and translation, mirroring the
//! reference's `test/language.test.ts`.

#![cfg(feature = "compiler")]

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use psychoscript::{
    DurableFunction, Failure, HostError, HostFunction, HostString, HostValue, Json, Limits,
    Namespace, Outcome, ProgramOptions, Returned, RunOutcome, Runtime, Translate,
    TranslateFunctions, TranslatePromises, to_bytes,
};
use serde_json::json;

fn value(rt: &Runtime, code: &str) -> Json {
    match rt.execute(code).result {
        Ok(v) => v.to_json(),
        Err(e) => panic!("expected success, got {}: {}", e.kind, e.message),
    }
}

fn error(rt: &Runtime, code: &str) -> psychoscript::Diagnostic {
    match rt.execute(code).result {
        Ok(v) => panic!("expected a failure, got {v}"),
        Err(e) => e,
    }
}

fn num(v: &HostValue) -> f64 {
    v.as_f64().unwrap_or(f64::NAN)
}

/// A latch the test opens by hand: a future that waits for it, and a way to wait until a call reached it.
#[derive(Clone, Default)]
struct Latch(Arc<(Mutex<LatchState>, Condvar)>);

#[derive(Default)]
struct LatchState {
    value: Option<HostValue>,
    reached: usize,
    wakers: Vec<Waker>,
}

impl Latch {
    /// Marks that a call reached the latch, and waits for it to open.
    fn wait(&self) -> LatchFuture {
        let (m, c) = &*self.0;
        m.lock().unwrap().reached += 1;
        c.notify_all();
        LatchFuture(self.clone())
    }

    fn open(&self, v: HostValue) {
        let (m, c) = &*self.0;
        let mut s = m.lock().unwrap();
        s.value = Some(v);
        for w in s.wakers.drain(..) {
            w.wake();
        }
        c.notify_all();
    }

    /// Waits until a call reached the latch.
    fn reached(&self) {
        let (m, c) = &*self.0;
        let mut s = m.lock().unwrap();
        while s.reached == 0 {
            s = c.wait_timeout(s, Duration::from_millis(10)).unwrap().0;
        }
    }
}

struct LatchFuture(Latch);

impl Future for LatchFuture {
    type Output = HostValue;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<HostValue> {
        let mut s = (self.0).0.0.lock().unwrap();
        match &s.value {
            Some(v) => Poll::Ready(v.clone()),
            None => {
                s.wakers.push(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

/// A future that never completes.
fn never() -> std::future::Pending<psychoscript::HostResult> {
    std::future::pending()
}

/// Runs `code` on another thread, waits until `reached` was reached, and suspends it: the suspend's answer, and what
/// the run returned. When the suspend fails, `after` lets the run go on to its end.
fn suspend_at<'c>(
    rt: &Runtime,
    code: impl Into<psychoscript::Code<'c>>,
    options: &ProgramOptions,
    reached: &Latch,
    after: impl FnOnce(),
) -> (Result<RunOutcome, psychoscript::SuspendError>, RunOutcome) {
    let code = code.into();
    std::thread::scope(|s| {
        let (tx, rx) = std::sync::mpsc::channel();
        let running = s.spawn(move || {
            let program = rt.program(code, options);
            tx.send(program.suspender()).unwrap();
            program.run_resumable().unwrap()
        });
        let suspender = rx.recv().unwrap();
        reached.reached();
        let answer = suspender.suspend(None);
        if answer.is_err() {
            after();
        }
        (answer, running.join().unwrap())
    })
}

fn suspended(o: RunOutcome) -> psychoscript::Suspended {
    match o {
        RunOutcome::Suspended(s) => s,
        RunOutcome::Done(o) => panic!("expected a suspended run, got {:?}", o.result),
    }
}

fn done(o: RunOutcome) -> Outcome {
    match o {
        RunOutcome::Done(o) => o,
        RunOutcome::Suspended(_) => panic!("expected the run to end"),
    }
}

// ---------- Host.fn ----------

#[test]
fn a_sync_function_returns_its_value_or_its_pending_work_as_a_promise() {
    let rt = Runtime::make().globals(|_| {
        [
            (
                "double",
                HostFunction::new(|args, _| HostValue::Number(num(&args[0]) * 2.0)),
            ),
            (
                "later",
                HostFunction::new(|args, _| {
                    let n = num(&args[0]);
                    Returned::Pending(Box::pin(async move { Ok(HostValue::Number(n + 1.0)) }))
                }),
            ),
        ]
    });
    assert_eq!(
        value(
            &rt,
            "const a = double(2); const b = later(a); return [a, b instanceof Promise, await b, typeof double]"
        ),
        json!([4, true, 5, "function"])
    );
}

#[test]
fn an_async_function_hands_the_program_a_promise() {
    let rt = Runtime::make().globals(|_| {
        [(
            "load",
            HostFunction::new_async(|args, _| async move { Ok(args[0].clone()) }),
        )]
    });
    assert_eq!(
        value(
            &rt,
            "const p = load(1); return [p instanceof Promise, await p]"
        ),
        json!([true, 1])
    );
}

// A host tag gets the cooked strings, then the substitutions, and the raw strings from its call (as dev's #156).
#[test]
fn a_host_tag_gets_the_raw_strings() {
    let tagged = |args: Vec<HostValue>, call: &psychoscript::Call| {
        let raw = call
            .raw_strings()
            .map(|r| HostValue::array(r.into_iter().map(HostValue::String)))
            .unwrap_or(HostValue::Null);
        HostValue::array([HostValue::array(args), raw])
    };
    let rt = Runtime::make().globals(move |_| {
        [
            ("tag", HostFunction::new(tagged)),
            (
                "later",
                HostFunction::new_async(move |args, call| async move { Ok(tagged(args, &call)) }),
            ),
        ]
    });
    assert_eq!(
        value(
            &rt,
            r#"const n = 1; const fake = Object.assign(["a"], { raw: ["a"] }); return [tag`a\n${n}b\x`, await later`c${n}`, tag("a", n), tag(fake)]"#
        ),
        json!([
            [[["a\n", null], 1], ["a\\n", "b\\x"]],
            [[["c", ""], 1], ["c", ""]],
            [["a", 1], null],
            [[["a"]], null]
        ])
    );
}

// A host tag's idempotent call that runs again on resume gets the same raw strings; a plain call still has none, and
// its saved state is as before.
#[test]
fn an_idempotent_host_tag_keeps_its_raw_strings_across_a_suspend() {
    let gate = Latch::default();
    let seen: Arc<Mutex<Vec<Option<Vec<HostString>>>>> = Arc::default();
    let (g, s) = (gate.clone(), seen.clone());
    let rt = Runtime::make().globals(move |_| {
        let (g, s) = (g.clone(), s.clone());
        [(
            "wait",
            HostFunction::new_async(move |_, call| {
                s.lock().unwrap().push(call.raw_strings());
                let wait = g.wait();
                async move { Ok(wait.await) }
            })
            .idempotent(),
        )]
    });
    let (answer, ran) = std::thread::scope(|s| {
        let program = rt.program(
            r"const n = 1; return await Promise.all([wait`a\n${n}b\x`, wait(n)])",
            &ProgramOptions::new(),
        );
        let suspender = program.suspender();
        let running = s.spawn(move || program.run_resumable().unwrap());
        while gate.0.0.lock().unwrap().reached < 2 {
            std::thread::sleep(Duration::from_millis(1));
        }
        (suspender.suspend(None), running.join().unwrap())
    });
    answer.unwrap();
    let state = suspended(ran).state;
    let calls = &state.0["state"]["host"]["calls"];
    assert_eq!(calls[0][8], json!(["a\\n", "b\\x"]));
    assert_eq!(calls[1].as_array().unwrap().len(), 8);
    gate.open(HostValue::Number(1.0));
    let outcome = done(
        rt.resume_bytes(&to_bytes(&state))
            .unwrap()
            .run_resumable()
            .unwrap(),
    );
    assert_eq!(outcome.result.unwrap(), json!([1, 1]));
    let raw = Some(vec![HostString::from("a\\n"), HostString::from("b\\x")]);
    assert_eq!(*seen.lock().unwrap(), vec![raw.clone(), None, raw, None]);
}

// A host tag's durable call that waits on its data again on resume gets the same raw strings.
#[test]
fn a_durable_host_tag_keeps_its_raw_strings_across_a_suspend() {
    let gate = Latch::default();
    let seen: Arc<Mutex<Vec<Option<Vec<HostString>>>>> = Arc::default();
    let (g, s) = (gate.clone(), seen.clone());
    let rt = Runtime::make().globals(move |_| {
        let (g, s, started) = (g.clone(), s.clone(), s.clone());
        [(
            "job",
            DurableFunction::new(
                move |_, call| {
                    started.lock().unwrap().push(call.raw_strings());
                    async { Ok(psychoscript::Data::Null) }
                },
                move |_, call| {
                    s.lock().unwrap().push(call.raw_strings());
                    let wait = g.wait();
                    async move { Ok(wait.await) }
                },
                |_, _| async {},
            ),
        )]
    });
    let (answer, ran) = suspend_at(
        &rt,
        r"return await job`c${1}\x`",
        &ProgramOptions::new(),
        &gate,
        || {},
    );
    answer.unwrap();
    let state = suspended(ran).state;
    gate.open(HostValue::Number(2.0));
    let outcome = done(
        rt.resume_bytes(&to_bytes(&state))
            .unwrap()
            .run_resumable()
            .unwrap(),
    );
    assert_eq!(outcome.result.unwrap(), json!(2));
    let raw = Some(vec![HostString::from("c"), HostString::from("\\x")]);
    assert_eq!(*seen.lock().unwrap(), vec![raw; 3]);
}

#[test]
fn a_sync_thenable_result_can_be_used_directly_awaited_or_chained() {
    let rt = Runtime::make().globals(|_| {
        [(
            "find",
            HostFunction::new(|_, _| {
                HostValue::object([("items", HostValue::array([1.0.into(), 2.0.into()]))])
            })
            .thenable(),
        )]
    });
    assert_eq!(
        value(
            &rt,
            "return [find().items.length, (await find()).items.length, await find().then((r) => r.items[1]), Object.keys(find())]"
        ),
        json!([2, 2, 2, ["items"]])
    );
}

#[test]
fn every_call_gets_its_key() {
    let keys = Arc::new(Mutex::new(Vec::new()));
    let seen = keys.clone();
    let rt = Runtime::make().globals(move |_| {
        let seen = seen.clone();
        [(
            "note",
            HostFunction::new(move |_, call| {
                seen.lock().unwrap().push(call.key());
                HostValue::Undefined
            }),
        )]
    });
    rt.program("note(); note()", &ProgramOptions::new().run_id("r"))
        .run()
        .unwrap();
    assert_eq!(*keys.lock().unwrap(), ["r:0", "r:1"]);
}

#[test]
fn arguments_and_results_cross_as_structured_copies() {
    let seen = Arc::new(Mutex::new(None));
    let kept = seen.clone();
    let rt = Runtime::make().globals(move |_| {
        let kept = kept.clone();
        [(
            "keep",
            HostFunction::new(move |args, _| {
                *kept.lock().unwrap() = Some(args[0].clone());
                HostValue::object([
                    ("when", HostValue::Date(0.0)),
                    ("tags", HostValue::Set(vec!["a".into()])),
                    (
                        "read",
                        HostFunction::new(|_, _| HostValue::from("called")).into(),
                    ),
                ])
            }),
        )]
    });
    assert_eq!(
        value(
            &rt,
            r#"const r = keep({ at: new Date(5), m: new Map([["k", 1]]) }); return [r.when.getTime(), r.tags.has("a"), r.read()]"#
        ),
        json!([0, true, "called"])
    );
    let seen = seen.lock().unwrap().clone().unwrap();
    assert!(matches!(seen.get("at"), Some(HostValue::Date(t)) if *t == 5.0));
    assert!(
        matches!(seen.get("m"), Some(HostValue::Map(m)) if m.len() == 1 && m[0].0.as_str() == Some("k") && m[0].1.as_f64() == Some(1.0))
    );
}

#[test]
fn a_function_inside_a_result_crosses_back_as_itself_only_to_a_function_that_takes_functions() {
    let rt = Runtime::make().globals(|_| {
        [
            (
                "open",
                HostFunction::new(|_, _| {
                    HostValue::object([(
                        "read",
                        HostFunction::new(|_, _| HostValue::from("called"))
                            .named("read")
                            .into(),
                    )])
                }),
            ),
            (
                "takes",
                HostFunction::new(|args, _| {
                    let read = args[0].get("read");
                    HostValue::Bool(
                        matches!(read, Some(HostValue::Function(f)) if f.name() == "read"),
                    )
                })
                .takes_functions(),
            ),
            ("refuses", HostFunction::new(|_, _| HostValue::Bool(true))),
        ]
    });
    assert_eq!(
        value(&rt, "return takes({ read: open().read })"),
        json!(true)
    );
    for code in ["refuses(open().read)", "takes(takes)", "takes(() => 1)"] {
        let e = error(&rt, code);
        assert!(
            e.message_lossy()
                .contains("contains a function, which cannot be passed to the host"),
            "{code}: {}",
            e.message
        );
    }
}

#[test]
fn a_constructible_function_is_called_by_new_and_gives_what_it_returns() {
    let rt = Runtime::make().globals(|_| {
        [
            (
                "Box",
                HostFunction::new(|args, _| HostValue::object([("item", args[0].clone())]))
                    .constructible(),
            ),
            (
                "Later",
                HostFunction::new(|args, _| {
                    let item = args[0].clone();
                    Returned::Pending(Box::pin(
                        async move { Ok(HostValue::object([("item", item)])) },
                    ))
                })
                .constructible(),
            ),
            ("plain", HostFunction::new(|_, _| HostValue::Number(1.0))),
        ]
    });
    assert_eq!(
        value(
            &rt,
            "return [new Box(1).item, (await new Later(2)).item, (await new Later(...[3])).item]"
        ),
        json!([1, 2, 3])
    );
    assert!(rt.execute("new plain()").result.is_err());
}

#[test]
#[should_panic(expected = "idempotent applies only to async functions")]
fn idempotent_applies_only_to_async_functions() {
    assert!(
        HostFunction::new_async(|_, _| async { Ok(HostValue::Undefined) })
            .idempotent()
            .is_idempotent()
    );
    let _ = HostFunction::new(|_, _| HostValue::Undefined).idempotent();
}

// ---------- Host.namespace and Host.fail ----------

fn api_runtime() -> Runtime {
    Runtime::make().globals(|_| {
        [
            (
                "api",
                HostValue::from(Namespace::new(
                    |path| {
                        Ok(match path.len() {
                            0 => vec!["issues".into()],
                            _ => vec!["list".into()],
                        })
                    },
                    |path| -> psychoscript::Resolved {
                        if path
                            .iter()
                            .map(|k| k.to_string())
                            .collect::<Vec<_>>()
                            .join(".")
                            == "issues.list"
                        {
                            return HostFunction::new_async(|_, _| async {
                                Ok(HostValue::array(["#1".into()]))
                            })
                            .into();
                        }
                        Failure::missing(format!(
                            "No api.{}",
                            path.iter()
                                .map(|k| k.to_string())
                                .collect::<Vec<_>>()
                                .join(".")
                        ))
                        .suggestions(["Try api.issues.list."])
                        .kind("NotFound")
                        .into()
                    },
                )),
            ),
            (
                "refuse",
                HostFunction::new(|_, _| -> psychoscript::HostResult {
                    Err(Failure::new("Refused", "Not today")
                        .suggestions(["Ask again."])
                        .into())
                })
                .into(),
            ),
        ]
    })
}

#[test]
fn a_namespace_is_a_lazy_path_addressed_object_of_functions() {
    let rt = api_runtime();
    assert_eq!(
        value(
            &rt,
            "return [await api.issues.list(), Object.keys(api), Object.keys(api.issues), typeof api.x]"
        ),
        json!([["#1"], ["issues"], ["list"], "function"])
    );
    // Numeric-key rejection on fused `ns[idx + 1]` (including custom `valueOf`) must match `ns[1]`.
    let plain = error(&rt, "return api[1]");
    let fused = error(
        &rt,
        "const ns = api; const idx = { valueOf() { return 0; } }; return ns[idx + 1]",
    );
    assert_eq!(
        (fused.kind.name(), fused.message_lossy().lines().next()),
        (plain.kind.name(), plain.message_lossy().lines().next())
    );
}

#[test]
fn a_missing_function_and_a_host_failure_keep_their_kind_and_suggestions() {
    let rt = api_runtime();
    let e = error(&rt, "return api.issues.nope()");
    assert_eq!(
        (e.kind.name(), e.message_lossy(), e.suggestions_lossy()),
        (
            "NotFound",
            "Error: No api.issues.nope\n    at <program>:1:8".to_owned(),
            vec!["Try api.issues.list.".to_owned()]
        )
    );
    let e = error(&rt, "refuse()");
    assert_eq!(
        (e.kind.name(), e.message_lossy(), e.suggestions_lossy()),
        (
            "Refused",
            "Error: Not today\n    at <program>:1:1".to_owned(),
            vec!["Ask again.".to_owned()]
        )
    );
}

// Own properties on callable host functions (as dev's #147): one value both called and with members.
#[test]
fn host_functions_have_their_own_properties() {
    let rt = Runtime::make().globals(|_| {
        let made = HostFunction::new(|args, _| args.into_iter().next().unwrap_or_default())
            .properties([("id", HostValue::from(7.0))]);
        [
            (
                "agent",
                HostValue::from(
                    HostFunction::new(|args, _| HostValue::from(num(&args[0]) + 1.0)).properties([
                        (
                            "start",
                            HostValue::from(HostFunction::new_async(|_, _| async {
                                Ok(HostValue::from("started"))
                            })),
                        ),
                        ("version", HostValue::from(2.0)),
                        (
                            "nested",
                            HostValue::object([("make", HostValue::from(made))]),
                        ),
                    ]),
                ),
            ),
            (
                "job",
                HostValue::from(
                    DurableFunction::new(
                        |_, _| async { Ok("k".into()) },
                        |_, _| async { Ok(HostValue::from("done")) },
                        |_, _| async {},
                    )
                    .properties([("kind", HostValue::from("durable"))]),
                ),
            ),
        ]
    });
    assert_eq!(
        value(
            &rt,
            "const m = agent.nested.make; return [agent(1), await agent.start(), agent.version, agent.start.name, \
             m(3), m.id, typeof agent, Object.keys(agent), await job(), job.kind]"
        ),
        json!([
            2,
            "started",
            2,
            "start",
            3,
            7,
            "function",
            ["start", "version", "nested"],
            "done",
            "durable"
        ])
    );
}

#[test]
fn a_host_function_property_is_found_again_on_resume() {
    let gate = Latch::default();
    let g = gate.clone();
    let rt = Runtime::make().globals(move |_| {
        let g = g.clone();
        [(
            "agent",
            HostFunction::new(|_, _| HostValue::from("called")).properties([(
                "wait",
                HostValue::from(
                    HostFunction::new_async(move |_, _| {
                        let wait = g.wait();
                        async move { Ok(wait.await) }
                    })
                    .idempotent(),
                ),
            )]),
        )]
    });
    let (_, ran) = suspend_at(
        &rt,
        "const w = await agent.wait(); return [w, agent()]",
        &ProgramOptions::new().run_id("p"),
        &gate,
        || {},
    );
    let suspended = suspended(ran);
    gate.open(HostValue::from("waited"));
    let outcome = done(
        rt.resume_bytes(&to_bytes(&suspended.state))
            .unwrap()
            .run_resumable()
            .unwrap(),
    );
    assert_eq!(outcome.result.unwrap(), json!(["waited", "called"]));
}

// ---------- per-run state ----------

#[test]
fn run_metadata_is_the_results_and_a_resumed_run_gets_it_back_with_fresh_globals() {
    let gate = Latch::default();
    let made = Arc::new(Mutex::new(0));
    let (g, m) = (gate.clone(), made.clone());
    let rt = Runtime::make().globals(move |run| {
        *m.lock().unwrap() += 1;
        if run.metadata().is_null() {
            run.set_metadata(json!({ "count": 0 }));
        }
        let (counting, g) = (run.clone(), g.clone());
        [
            (
                "count",
                HostFunction::new(move |_, _| {
                    counting.update_metadata(|m| {
                        let mut j = m.to_json();
                        let n = j["count"].as_f64().unwrap_or(0.0) + 1.0;
                        j["count"] = json!(n as i64);
                        *m = j.into();
                        HostValue::Number(n)
                    })
                }),
            ),
            (
                "wait",
                HostFunction::new_async(move |_, _| {
                    let wait = g.wait();
                    async move { Ok(wait.await) }
                })
                .idempotent(),
            ),
        ]
    });
    let (answer, ran) = suspend_at(
        &rt,
        "count(); count(); await wait(); return count()",
        &ProgramOptions::new().run_id("m"),
        &gate,
        || {},
    );
    let suspended = suspended(ran);
    assert_eq!(self::suspended(answer.unwrap()).state, suspended.state);
    assert_eq!(
        suspended.state.0["header"]["metadata"],
        json!({ "count": 2 })
    );
    gate.open(HostValue::Undefined);
    let outcome = done(
        rt.resume_bytes(&to_bytes(&suspended.state))
            .unwrap()
            .run_resumable()
            .unwrap(),
    );
    assert_eq!(outcome.result.unwrap(), json!(3));
    assert_eq!(outcome.metadata, json!({ "count": 3 }));
    // Made at the start and at the resume (and at every step in the round-trip test mode).
    assert!(*made.lock().unwrap() >= 2);
}

#[test]
fn a_suspend_fails_while_a_call_that_isnt_idempotent_runs() {
    let called = Latch::default();
    let c = called.clone();
    let rt = Runtime::make().globals(move |_| {
        let c = c.clone();
        [(
            "slow",
            HostFunction::new_async(move |_, _| {
                let wait = c.wait();
                async move { Ok(wait.await) }
            }),
        )]
    });
    let (answer, ran) = suspend_at(&rt, "await slow()", &ProgramOptions::new(), &called, || {
        called.open(HostValue::Undefined)
    });
    let error = answer.unwrap_err();
    assert_eq!(
        error
            .running
            .iter()
            .map(|c| c.path.as_str())
            .collect::<Vec<_>>(),
        ["slow"]
    );
    assert!(done(ran).result.is_ok());
}

#[test]
fn a_suspend_fails_while_a_call_holds_a_host_function_even_an_idempotent_one() {
    let called = Latch::default();
    let c = called.clone();
    let rt = Runtime::make().globals(move |_| {
        let c = c.clone();
        [
            (
                "open",
                HostFunction::new(|_, _| {
                    HostValue::object([(
                        "read",
                        HostFunction::new(|_, _| HostValue::from("called")).into(),
                    )])
                }),
            ),
            (
                "slow",
                HostFunction::new_async(move |_, _| {
                    let wait = c.wait();
                    async move { Ok(wait.await) }
                })
                .idempotent()
                .takes_functions(),
            ),
        ]
    });
    let (answer, ran) = suspend_at(
        &rt,
        "await slow(open().read)",
        &ProgramOptions::new(),
        &called,
        || called.open(HostValue::Undefined),
    );
    let error = answer.unwrap_err();
    assert_eq!(
        error
            .running
            .iter()
            .map(|c| c.path.as_str())
            .collect::<Vec<_>>(),
        ["slow"]
    );
    assert!(done(ran).result.is_ok());
}

#[test]
fn a_durable_function_keeps_running_across_a_suspend_and_is_waited_on_again() {
    let jobs: Arc<Mutex<Vec<(String, Latch)>>> = Arc::default();
    let waiting = Latch::default();
    let (j, w) = (jobs.clone(), waiting.clone());
    let rt = Runtime::make().globals(move |_| {
        let (started, waited, w) = (j.clone(), j.clone(), w.clone());
        [(
            "job",
            DurableFunction::new(
                move |_, call| {
                    let key = call.key();
                    started
                        .lock()
                        .unwrap()
                        .push((key.clone(), Latch::default()));
                    async move { Ok(key.into()) }
                },
                move |key, _| {
                    let latch = waited
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|(k, _)| key.as_string().is_some_and(|s| s == k))
                        .map(|(_, l)| l.clone())
                        .unwrap();
                    let reached = w.wait();
                    async move {
                        drop(reached);
                        Ok(latch.wait().await)
                    }
                },
                |_, _| async {},
            ),
        )]
    });
    // Suspended in `wait`, so the call is started and its data saved.
    let (answer, ran) = suspend_at(
        &rt,
        "return (await job()) + 1",
        &ProgramOptions::new().run_id("d"),
        &waiting,
        || {},
    );
    answer.unwrap();
    let suspended = suspended(ran);
    let latch = jobs.lock().unwrap()[0].1.clone();
    assert_eq!(jobs.lock().unwrap()[0].0, "d:0");
    latch.open(HostValue::Number(41.0));
    let outcome = done(
        rt.resume(&suspended.state)
            .unwrap()
            .run_resumable()
            .unwrap(),
    );
    assert_eq!(outcome.result.unwrap(), json!(42));
}

// ---------- translate ----------

type Calls = Arc<Mutex<Vec<Vec<HostValue>>>>;

fn translating(translate: Translate, limits: Limits) -> (Runtime, Calls) {
    let calls: Calls = Arc::default();
    let kept = calls.clone();
    let rt = Runtime::make()
        .translate(translate)
        .limits(limits)
        .globals(move |_| {
            let (keep, send) = (kept.clone(), kept.clone());
            [
                (
                    "keep",
                    HostFunction::new(move |args, _| {
                        keep.lock().unwrap().push(args);
                        HostValue::Undefined
                    }),
                ),
                (
                    "send",
                    HostFunction::new_async(move |args, _| {
                        send.lock().unwrap().push(args);
                        async { Ok(HostValue::Undefined) }
                    }),
                ),
                (
                    "later",
                    HostFunction::new_async(|args, _| async move { Ok(args[0].clone()) }),
                ),
                ("never", HostFunction::new_async(|_, _| never())),
            ]
        });
    (rt, calls)
}

fn json_of(calls: &Calls) -> Json {
    Json::Array(
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|args| {
                Json::Array(
                    args.iter()
                        .map(|a| a.to_json().unwrap_or(json!("undefined")))
                        .collect(),
                )
            })
            .collect(),
    )
}

#[test]
fn by_default_a_function_or_a_promise_inside_an_argument_fails_the_call() {
    let (strict, _) = translating(Translate::default(), Limits::default());
    for (code, message) in [
        (
            "keep({ f() {} })",
            "Argument 1 to keep contains a function, which cannot be passed to the host.",
        ),
        (
            "keep([Promise.resolve(1)])",
            "Argument 1 to keep contains an un-awaited Promise, which cannot be passed",
        ),
        (
            "await send(() => 1)",
            "Argument 1 to send contains a function",
        ),
    ] {
        let e = error(&strict, code);
        assert!(e.message_lossy().contains(message), "{code}: {}", e.message);
    }
}

#[test]
fn functions_drop_leaves_functions_out_as_json_stringify_does() {
    let (rt, calls) = translating(
        Translate {
            functions: TranslateFunctions::Drop,
            ..Translate::default()
        },
        Limits::default(),
    );
    value(
        &rt,
        r#"keep({ q: "x", format(v) { return v }, nested: { f: Math.max } }, [1, () => 2, keep], () => 3, new Map([["k", () => 1]]))"#,
    );
    let args = calls.lock().unwrap()[0].clone();
    assert_eq!(args[0].to_json(), Some(json!({ "q": "x", "nested": {} })));
    assert_eq!(args[1].to_json(), Some(json!([1, null, null])));
    assert!(matches!(args[2], HostValue::Undefined));
    assert!(
        matches!(&args[3], HostValue::Map(m) if m.len() == 1 && matches!(m[0].1, HostValue::Undefined))
    );
    let e = error(&rt, "keep({ p: Promise.resolve(1) })");
    assert!(
        e.message_lossy().contains("un-awaited Promise"),
        "{}",
        e.message
    );
}

#[test]
fn promises_await_waits_for_every_promise_inside_the_arguments_and_uses_its_value() {
    let (rt, calls) = translating(
        Translate {
            promises: TranslatePromises::Await,
            ..Translate::default()
        },
        Limits::default(),
    );
    assert_eq!(
        value(
            &rt,
            r#"
              const slow = (async () => { await null; await null; return "slow" })()
              const a = keep({ n: Promise.resolve(5), list: [later(1), slow] }, later({ deep: later(2) }))
              const b = await send(slow, new Promise((resolve) => resolve(later(3))))
              return [a, b]
            "#
        ),
        json!([null, null])
    );
    assert_eq!(
        json_of(&calls),
        json!([[{ "n": 5, "list": [1, "slow"] }, { "deep": 2 }], ["slow", 3]])
    );
    let e = error(&rt, "keep({ f() {} })");
    assert!(
        e.message_lossy().contains("contains a function"),
        "{}",
        e.message
    );
}

#[test]
fn promises_await_fails_the_call_with_a_rejections_reason() {
    let (rt, calls) = translating(
        Translate {
            promises: TranslatePromises::Await,
            ..Translate::default()
        },
        Limits::default(),
    );
    assert_eq!(
        value(
            &rt,
            r#"
              const failing = () => Promise.reject(new RangeError("nope"))
              let thrown
              try { keep({ n: failing() }) } catch (error) { thrown = error }
              const sent = send([later(1), failing()])
              return [thrown instanceof RangeError, thrown.message, sent instanceof Promise, await sent.catch((e) => e.message)]
            "#
        ),
        json!([true, "nope", true, "nope"])
    );
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn promises_await_waits_on_a_promise_that_never_settles_until_the_timeout() {
    let (rt, _) = translating(
        Translate {
            promises: TranslatePromises::Await,
            ..Translate::default()
        },
        Limits {
            timeout_ms: Some(50),
            ..Limits::default()
        },
    );
    assert_eq!(
        error(&rt, "keep({ n: never() })").kind.name(),
        "TimeoutExceeded"
    );
}

#[test]
fn promises_await_keeps_waiting_across_a_suspend() {
    let gate = Latch::default();
    let calls: Calls = Arc::default();
    let (g, kept) = (gate.clone(), calls.clone());
    let rt = Runtime::make()
        .translate(Translate {
            promises: TranslatePromises::Await,
            ..Translate::default()
        })
        .globals(move |_| {
            let (g, kept) = (g.clone(), kept.clone());
            [
                (
                    "keep",
                    HostFunction::new(move |args, _| {
                        kept.lock().unwrap().push(args);
                        HostValue::from("kept")
                    }),
                ),
                (
                    "slow",
                    HostFunction::new_async(move |_, _| {
                        let wait = g.wait();
                        async move { Ok(wait.await) }
                    })
                    .idempotent(),
                ),
            ]
        });
    let (answer, ran) = suspend_at(
        &rt,
        "return [keep({ n: slow() }), await slow()]",
        &ProgramOptions::new(),
        &gate,
        || {},
    );
    answer.unwrap();
    let suspended = suspended(ran);
    assert!(calls.lock().unwrap().is_empty());
    gate.open(HostValue::Number(7.0));
    let outcome = done(
        rt.resume(&suspended.state)
            .unwrap()
            .run_resumable()
            .unwrap(),
    );
    assert_eq!(outcome.result.unwrap(), json!(["kept", 7]));
    assert_eq!(json_of(&calls), json!([[{ "n": 7 }]]));
}

#[test]
fn metadata_and_durable_data_keep_unpaired_surrogates_across_a_suspend() {
    let lone = HostString::from_utf16(&[u16::from(b'a'), 0xd800]);
    let waiting = Latch::default();
    let (w, kept) = (waiting.clone(), lone.clone());
    let seen: Arc<Mutex<Vec<psychoscript::Data>>> = Arc::default();
    let saw = seen.clone();
    let rt = Runtime::make().globals(move |run| {
        let (run, w, kept, saw) = (run.clone(), w.clone(), kept.clone(), saw.clone());
        [
            (
                "remember",
                HostValue::from(HostFunction::new(move |args, _| {
                    run.set_metadata(psychoscript::Data::String(
                        args[0].as_host_string().unwrap(),
                    ));
                    HostValue::Undefined
                })),
            ),
            (
                "job",
                DurableFunction::new(
                    move |_, _| {
                        let data = psychoscript::Data::String(kept.clone());
                        async move { Ok(data) }
                    },
                    move |data, _| {
                        saw.lock().unwrap().push(data.clone());
                        let wait = w.wait();
                        async move { Ok(wait.await) }
                    },
                    |_, _| async {},
                )
                .into(),
            ),
        ]
    });
    let (answer, ran) = suspend_at(
        &rt,
        r#"remember("a\ud800"); return await job()"#,
        &ProgramOptions::new(),
        &waiting,
        || {},
    );
    answer.unwrap();
    let state = suspended(ran).state;
    waiting.open(HostValue::Number(1.0));
    let outcome = done(
        rt.resume_bytes(&to_bytes(&state))
            .unwrap()
            .run_resumable()
            .unwrap(),
    );
    assert_eq!(outcome.metadata, psychoscript::Data::String(lone.clone()));
    assert_eq!(
        *seen.lock().unwrap(),
        vec![psychoscript::Data::String(lone.clone()); 2]
    );
}

fn compiled(rt: &Runtime, code: &str) -> psychoscript::Compiled {
    rt.compile(code)
        .unwrap_or_else(|d| panic!("expected a compiled program, got {}", d.message))
}

fn twice_runtime() -> Runtime {
    Runtime::make().globals(|_| {
        [(
            "twice",
            HostFunction::new(|args, _| HostValue::Number(num(&args[0]) * 2.0)),
        )]
    })
}

/// A run's result and logs, to compare two runs.
fn shown(o: &Outcome) -> String {
    format!("{:?} {:?}", o.result, o.logs)
}

#[test]
fn a_compiled_program_runs_as_its_source_does_again_and_at_once_with_each_runs_bindings() {
    let rt = twice_runtime();
    let code = "let n = 0; for (const x of xs) n += twice(x); return [n, typeof seen]";
    let program = compiled(&rt, code);
    let with = |xs: Json| ProgramOptions::new().bindings([("xs", xs)]);
    let results: Vec<Json> = std::thread::scope(|s| {
        let runs: Vec<_> = [json!([1]), json!([2, 3]), json!([4, 5, 6])]
            .into_iter()
            .map(|xs| {
                let (rt, program, options) = (&rt, program.clone(), with(xs));
                s.spawn(move || rt.execute_with(&program, &options).json().unwrap())
            })
            .collect();
        runs.into_iter().map(|r| r.join().unwrap()).collect()
    });
    assert_eq!(
        results,
        vec![
            json!([2, "undefined"]),
            json!([10, "undefined"]),
            json!([30, "undefined"])
        ]
    );
    let options = with(json!([7]));
    assert_eq!(
        shown(&rt.execute_with(&program, &options)),
        shown(&rt.execute_with(code, &options))
    );
}

#[test]
fn compiling_gives_the_diagnostic_a_run_would_fail_with_first_unsupported_syntax_still_fails_where_it_runs()
 {
    let rt = twice_runtime();
    for code in ["  ", "return (", "export const x = 1"] {
        let d = rt.compile(code).expect_err(code);
        assert_eq!(
            format!("{:?}", Err::<(), _>(d)),
            format!("{:?}", rt.execute(code).result)
        );
    }
    let unsupported = "const a = 1; class A {}";
    assert_eq!(
        shown(&rt.execute(&compiled(&rt, unsupported))),
        shown(&rt.execute(unsupported))
    );
}

#[test]
fn a_state_saved_from_a_compiled_program_is_its_sources_and_resumes_like_it() {
    let gate = Latch::default();
    let g = gate.clone();
    let rt = Runtime::make().globals(move |_| {
        let g = g.clone();
        [(
            "wait",
            HostFunction::new_async(move |_, _| {
                let wait = g.wait();
                async move { Ok(wait.await) }
            })
            .idempotent(),
        )]
    });
    let code = "const a = 20; await wait(); return a + 22";
    let program = compiled(&rt, code);
    let options = ProgramOptions::new().run_id("c");
    let (answer, ran) = suspend_at(&rt, &program, &options, &gate, || {});
    answer.unwrap();
    let state = suspended(ran).state;
    assert_eq!(state.0["header"]["source"]["code"], json!(code));
    gate.open(HostValue::Undefined);
    let outcome = done(
        rt.resume_bytes(&to_bytes(&state))
            .unwrap()
            .run_resumable()
            .unwrap(),
    );
    assert_eq!(outcome.result.unwrap(), json!(42));
}

#[test]
fn a_located_host_error_is_caught_as_its_class_and_located_at_the_call() {
    let bad = || HostError::located("TypeError", "bad arg");
    let forms = [
        HostFunction::new(move |_, _| -> psychoscript::HostResult { Err(bad()) }),
        HostFunction::new(move |_, _| Returned::Pending(Box::pin(async move { Err(bad()) }))),
        HostFunction::new(move |_, _| Returned::Block(Box::pin(async move { Err(bad()) }))),
        HostFunction::new_async(move |_, _| async move { Err(bad()) }),
        HostFunction::new(move |_, _| -> psychoscript::HostResult { Err(bad()) }).thenable(),
    ];
    for f in forms {
        let rt = Runtime::make().globals(move |_| [("f", HostValue::from(f.clone()))]);
        assert_eq!(
            value(
                &rt,
                "try { await f() } catch (e) { return [e instanceof TypeError, e.constructor === TypeError, e.message, e.stack] }",
            ),
            json!([
                true,
                true,
                "bad arg",
                "TypeError: bad arg\n    at <program>:1:13"
            ])
        );
        let e = error(&rt, "await null\nawait f()");
        assert_eq!(
            (e.kind.name(), e.message_lossy(), e.location),
            (
                "ExecutionFailure",
                "TypeError: bad arg\n    at <program>:2:7".into(),
                Some((2, 7))
            )
        );
    }
    // Returned as a value, it is an error like any other.
    let rt = Runtime::make().globals(|_| {
        [(
            "f",
            HostValue::from(HostFunction::new(|_, _| {
                HostError::located("TypeError", "bad arg")
            })),
        )]
    });
    assert_eq!(
        value(
            &rt,
            "const e = f(); return [e instanceof TypeError, e.message, e.stack]"
        ),
        json!([true, "bad arg", "TypeError: bad arg"])
    );
}

#[test]
fn register_arith_and_elem_local_to_namespace_and_suspend_resume() {
    // 1. Namespace numeric-key rejection on GetElemLocalTo (off == 0 and off > 0).
    let ns_rt = Runtime::make().globals(|_| {
        [(
            "tools",
            HostValue::from(Namespace::new(
                |_| Ok(vec!["ping".into()]),
                |path| -> psychoscript::Resolved {
                    if path.len() == 1 && path[0] == "ping" {
                        HostFunction::new(|_, _| Ok(HostValue::from("pong"))).into()
                    } else {
                        Failure::missing("not found").into()
                    }
                },
            )),
        )]
    });
    let e0 = error(
        &ns_rt,
        "const i = 0;
const v = tools[i];
return v;",
    );
    assert!(
        e0.message_lossy().contains("TypeError"),
        "{}",
        e0.message_lossy()
    );
    let e1 = error(
        &ns_rt,
        "const i = 0;
const v = tools[i + 1];
return v;",
    );
    assert!(
        e1.message_lossy().contains("TypeError"),
        "{}",
        e1.message_lossy()
    );
    assert_eq!(
        value(
            &ns_rt,
            r#"const k = "ping"; const fn = tools[k]; return fn();"#,
        ),
        json!("pong")
    );

    // Helper: issues a suspend before starting so the first back-edge inside valueOf() or a getter
    // suspends cleanly, saves via to_bytes(), and resumes in a brand-new Runtime.
    let roundtrip_suspend = |code: &str, expected: Json| {
        let rt = Runtime::make();
        let program = rt.program(code, &ProgramOptions::new());
        let suspender = program.suspender();
        let (outcome, answer) = std::thread::scope(|s| {
            let h = s.spawn(move || suspender.suspend(None));
            std::thread::sleep(Duration::from_millis(25));
            (program.run_resumable().unwrap(), h.join().unwrap())
        });
        let saved = suspended(outcome).state;
        assert_eq!(suspended(answer.unwrap()).state, saved);
        let resumed = done(
            Runtime::make()
                .resume_bytes(&to_bytes(&saved))
                .unwrap()
                .run_resumable()
                .unwrap(),
        );
        assert_eq!(resumed.result.unwrap(), expected);
    };

    // 2. Suspend + snapshot round-trip inside valueOf() during AddLocal3 and MulLocal3.
    roundtrip_suspend(
        r#"
        function run() {
            const a = { valueOf() { let n = 0; for (let i = 0; i < 200000; i++) n += 1; return n - 199997; } };
            const b = 7;
            let c = a + b;
            let d = 10;
            d = c * b;
            return [c, d];
        }
        return run();
        "#,
        json!([10, 70]),
    );

    // 3a. Suspend + snapshot round-trip inside a getter reached via GetElemLocalTo (off > 0 and off == 0).
    roundtrip_suspend(
        r#"
        function run() {
            const obj = {
                base: 100,
                get 2() { let n = 0; for (let i = 0; i < 200000; i++) n += 1; return this.base + (n - 199977); },
            };
            const idx = 1;
            const res = obj[idx + 1];
            const idx2 = 2;
            const res2 = obj[idx2];
            const extra = 5;
            const total = res + extra;
            return [res, res2, total];
        }
        return run();
        "#,
        json!([123, 123, 128]),
    );

    // 3b. Suspend + snapshot round-trip inside key.valueOf() during GetElemLocalTo with a getter target.
    roundtrip_suspend(
        r#"
        function run() {
            const obj = {
                base: 50,
                get 4() { return this.base + 7; },
            };
            const k = { valueOf() { let n = 0; for (let i = 0; i < 200000; i++) n += 1; return n - 199997; } };
            const v = obj[k + 1];
            const one = 1;
            const v2 = v + one;
            return [v, v2];
        }
        return run();
        "#,
        json!([57, 58]),
    );

    // 4. Throwing valueOf() mid-op leaves dst unchanged / in TDZ.
    let err_out = value(
        &ns_rt,
        r#"
        function run() {
            const boom = { valueOf() { throw new RangeError("boom"); } };
            const b = 1;
            let keep = 99;
            let caught1 = false;
            try { keep = boom + b; } catch (e) { caught1 = e instanceof RangeError; }
            let caught2 = false;
            try {
                let fresh = boom + b;
                return fresh;
            } catch (e) {
                caught2 = e instanceof RangeError;
            }
            const arr = [1, 2];
            let keep2 = 55;
            let caught3 = false;
            try { keep2 = arr[boom + 1]; } catch (e) { caught3 = e instanceof RangeError; }
            return [keep, caught1, caught2, keep2, caught3];
        }
        return run();
        "#,
    );
    assert_eq!(err_out, json!([99, true, true, 55, true]));
}

#[test]
fn direct_host_ctx_primitives_array_push_with_str_freeze_and_call() {
    let rt = Runtime::make().globals(|_| {
        [(
            "exercise",
            HostFunction::direct(|ctx, args| {
                let arr = args.get(0);
                let label = args.get(1);
                let cb = args.get(2);

                let text = ctx
                    .with_str(label, |s| format!("{s}:ok"))
                    .ok_or_else(|| ctx.type_error("expected string"))?;
                let text_val = ctx.string(&text);
                let pushed = ctx.array_push(arr, text_val)?;
                if !pushed {
                    return Err(ctx.type_error("expected array"));
                }

                // Invoke callback with 0, 1, 8, and 12 args.
                let r0 = ctx.call(cb, psychoscript::Val::undefined(), &[])?;
                let r1 = ctx.call(
                    cb,
                    psychoscript::Val::undefined(),
                    &[psychoscript::Val::num(1.0)],
                )?;
                let args8: Vec<_> = (1..=8).map(|i| psychoscript::Val::num(i as f64)).collect();
                let r8 = ctx.call(cb, psychoscript::Val::undefined(), &args8)?;
                let args12: Vec<_> = (1..=12).map(|i| psychoscript::Val::num(i as f64)).collect();
                let r12 = ctx.call(cb, psychoscript::Val::undefined(), &args12)?;

                let out = ctx.object();
                ctx.set(out, "r0", r0)?;
                ctx.set(out, "r1", r1)?;
                ctx.set(out, "r8", r8)?;
                ctx.set(out, "r12", r12)?;
                ctx.freeze(out);
                Ok(out)
            }),
        )]
    });

    let out = value(
        &rt,
        r#"
        "use strict";
        const a = ["first"];
        const sum = (...xs) => xs.reduce((p, c) => p + c, 0);
        const res = exercise(a, "héllo", sum);
        let frozenThrew = false;
        try { res.r0 = 999; } catch (e) { frozenThrew = e instanceof TypeError; }
        return {
            a,
            r0: res.r0,
            r1: res.r1,
            r8: res.r8,
            r12: res.r12,
            isFrozen: Object.isFrozen(res),
            frozenThrew,
        };
        "#,
    );
    assert_eq!(
        out,
        json!({
            "a": ["first", "héllo:ok"],
            "r0": 0,
            "r1": 1,
            "r8": 36,
            "r12": 78,
            "isFrozen": true,
            "frozenThrew": true,
        })
    );
}

#[test]
fn for_loop_and_local_imm_survive_suspend_and_snapshot_roundtrip() {
    // 1. Mid-loop suspend + snapshot round-trip at ForLoopLt/ForLoopLe back-edges must not
    //    skip or double-increment the loop index.
    let gate = Latch::default();
    let g = gate.clone();
    let rt = Runtime::make().globals(move |_| {
        let g = g.clone();
        [(
            "ready",
            HostValue::from(HostFunction::new(move |_, _| {
                drop(g.wait());
                HostValue::Undefined
            })),
        )]
    });
    let code = r#"
        const n = 20000;
        let sum = 0;
        let iters = 0;
        for (let i = 0; i < n; i++) {
            if (i === 10) ready();
            sum += i;
            iters++;
        }
        const m = 500;
        let leSum = 0;
        for (let j = 0; j <= m; j++) {
            leSum += j;
        }
        return [sum, iters, leSum];
    "#;
    let program = compiled(&rt, code);
    let options = ProgramOptions::new().run_id("forloop-backedge-rt");
    let (answer, ran) = suspend_at(&rt, &program, &options, &gate, || {});
    // Even if the loop finished before suspend landed, either outcome must produce exact totals;
    // when suspended, snapshot round-trip via to_bytes/resume_bytes must produce exact totals.
    let outcome = match (answer, ran) {
        (Ok(_), RunOutcome::Suspended(s)) => done(
            rt.resume_bytes(&to_bytes(&s.state))
                .unwrap()
                .run_resumable()
                .unwrap(),
        ),
        (_, RunOutcome::Done(o)) => o,
        (Err(e), RunOutcome::Suspended(_)) => panic!("suspend err with suspended run: {e:?}"),
    };
    assert_eq!(
        outcome.result.unwrap(),
        json!([199_990_000, 20_000, 125_250])
    );

    // 2. Deterministic back-edge suspend via await inside a ForLoopLt body + snapshot round-trip.
    let gate_await = Latch::default();
    let ga = gate_await.clone();
    let rt_await = Runtime::make().globals(move |_| {
        let ga = ga.clone();
        [(
            "wait",
            HostValue::from(
                HostFunction::new_async(move |_, _| {
                    let w = ga.wait();
                    async move { Ok(w.await) }
                })
                .idempotent(),
            ),
        )]
    });
    let code_await = r#"
        const n = 5;
        const trace = [];
        for (let i = 0; i < n; i++) {
            trace.push(i);
            if (i === 2) await wait();
        }
        return trace.join(",");
    "#;
    let prog_await = compiled(&rt_await, code_await);
    let (ans_a, ran_a) = suspend_at(
        &rt_await,
        &prog_await,
        &ProgramOptions::new().run_id("forloop-await-rt"),
        &gate_await,
        || {},
    );
    ans_a.unwrap();
    let state_a = suspended(ran_a).state;
    gate_await.open(HostValue::Undefined);
    let out_a = done(
        rt_await
            .resume_bytes(&to_bytes(&state_a))
            .unwrap()
            .run_resumable()
            .unwrap(),
    );
    assert_eq!(out_a.result.unwrap(), json!("0,1,2,3,4"));

    // 3. Suspend + snapshot round-trip inside valueOf() of SubImmLocalTo and ForLoopLt/Le slow paths.
    let gate2 = Latch::default();
    let g2 = gate2.clone();
    let rt2 = Runtime::make().globals(move |_| {
        let g2 = g2.clone();
        [(
            "spinReady",
            HostValue::from(HostFunction::new(move |_, _| {
                drop(g2.wait());
                HostValue::Undefined
            })),
        )]
    });
    let code2 = r#"
        let calls = 0;
        const src = {
            valueOf() {
                calls++;
                if (calls === 1) {
                    spinReady();
                    let spin = 0;
                    const s = 50000;
                    for (let k = 0; k < s; k++) spin += k;
                    void spin;
                }
                return 10;
            }
        };
        const a = 1 - src;
        const b = src + 5;
        const c = src - 3;
        const d = src * 4;
        const e = src / 2;
        let limHits = 0;
        const lim = {
            valueOf() {
                limHits++;
                return 3;
            }
        };
        let total = 0;
        for (let i = 0; i < lim; i++) {
            total += i;
        }
        let bothLimVal = 2;
        const bothLim = { valueOf() { return bothLimVal; } };
        let bothSum = 0;
        for (let i = 0; i <= bothLim; i++) {
            bothSum += Number(i);
            if (i === 0) {
                i = { valueOf() { bothLimVal = 4; return 2; } };
            }
        }
        return [a, b, c, d, e, total, calls, limHits, bothSum];
    "#;
    let program2 = compiled(&rt2, code2);
    let (ans2, ran2) = suspend_at(
        &rt2,
        &program2,
        &ProgramOptions::new().run_id("localimm-valueof-rt"),
        &gate2,
        || {},
    );
    let outcome2 = match (ans2, ran2) {
        (Ok(_), RunOutcome::Suspended(s)) => done(
            rt2.resume_bytes(&to_bytes(&s.state))
                .unwrap()
                .run_resumable()
                .unwrap(),
        ),
        (_, RunOutcome::Done(o)) => o,
        (Err(e), RunOutcome::Suspended(_)) => panic!("suspend err with suspended run: {e:?}"),
    };
    assert_eq!(
        outcome2.result.unwrap(),
        json!([-9, 15, 7, 40, 5, 3, 5, 4, 7])
    );
}
