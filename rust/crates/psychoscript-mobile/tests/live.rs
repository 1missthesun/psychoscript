use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use psychoscript_mobile::{
    FetchCompletion, FetchRequest, FetchResponse, FetchTransport, GpuCanvasState, HttpHeader,
    LiveExit, LiveHandler, LiveOptions, LiveRun, Program, PsychoScriptError, is_public_address,
};

const LOOP: &str = r#"
const input = __input()
__host.post({ type: "hello", n: input.n })
let frames = 0
while (true) {
  const m = await __host.receive()
  if (m.type === "frame") { frames++; __host.post({ type: "draw", frames, at: m.at }) }
  if (m.type === "sleep") { const t = __host.now(); await __host.sleep(m.ms); __host.post({ type: "slept", took: __host.now() - t }) }
  if (m.type === "spin") { while (true) {} }
  if (m.type === "flood") { for (let i = 0; i < 300; i++) __host.post({ i }) ; __host.post({ type: "flooded" }) }
  if (m.type === "throw") throw new TypeError("bad frame")
  if (m.type === "resumed") __host.post({ type: "resumed", pausedMs: m.pausedMs })
  if (m.type === "fetch") {
    try { __host.post({ type: "fetched", response: await __host.fetch(m.request) }) }
    catch (e) { __host.post({ type: "rejected", kind: e.kind, message: e.message }) }
  }
  if (m.type === "fetch5") {
    const all = await Promise.allSettled([1, 2, 3, 4, 5].map(() => __host.fetch(m.request)))
    __host.post({ type: "settled", kinds: all.map(r => r.status === "fulfilled" ? "ok" : r.reason.kind) })
  }
  if (m.type === "done") return { frames }
}
"#;

#[derive(Debug)]
enum Event {
    Post(serde_json::Value),
    Warning(String),
    Exit(LiveExit),
}

struct Handler(Mutex<Sender<Event>>);

impl LiveHandler for Handler {
    fn on_posts_bytes(&self, _messages: Vec<Vec<u8>>) {}
    fn on_posts(&self, messages_json: Vec<String>) {
        let tx = self.0.lock().unwrap();
        for m in messages_json {
            let _ = tx.send(Event::Post(serde_json::from_str(&m).unwrap()));
        }
    }
    fn on_warning(&self, message: String) {
        let _ = self.0.lock().unwrap().send(Event::Warning(message));
    }
    fn on_gpu_canvas(&self, _key: Option<String>, _state: GpuCanvasState) {}
    fn on_exit(&self, exit: LiveExit) {
        let _ = self.0.lock().unwrap().send(Event::Exit(exit));
    }
}

fn handler() -> (Box<dyn LiveHandler>, Receiver<Event>) {
    let (tx, rx) = channel();
    (Box::new(Handler(Mutex::new(tx))), rx)
}

fn next(rx: &Receiver<Event>) -> Event {
    rx.recv_timeout(Duration::from_secs(5)).expect("an event")
}

fn post(rx: &Receiver<Event>) -> serde_json::Value {
    match next(rx) {
        Event::Post(v) => v,
        other => panic!("expected a post, got {other:?}"),
    }
}

fn start_run(options: LiveOptions) -> (Arc<LiveRun>, Receiver<Event>) {
    let program = Program::new(LOOP.into(), "__input".into()).unwrap();
    let (h, rx) = handler();
    let run = program
        .start_live(r#"{"n":7}"#.into(), h, options, None, None)
        .unwrap();
    assert_eq!(post(&rx), serde_json::json!({ "type": "hello", "n": 7 }));
    (run, rx)
}

#[test]
fn frames_then_finish() {
    let (run, rx) = start_run(LiveOptions::default());
    for i in 1..=3 {
        run.deliver(format!(r#"{{"type":"frame","at":{i}}}"#))
            .unwrap();
        assert_eq!(
            post(&rx),
            serde_json::json!({ "type": "draw", "frames": i, "at": i })
        );
    }
    run.deliver(r#"{"type":"done"}"#.into()).unwrap();
    match next(&rx) {
        Event::Exit(LiveExit::Finished { result_json }) => {
            assert_eq!(result_json, r#"{"frames":3}"#)
        }
        other => panic!("{other:?}"),
    }
    assert!(!run.is_running());
    assert!(matches!(
        run.deliver("{}".into()),
        Err(PsychoScriptError::InvalidState { .. })
    ));
    assert!(matches!(
        run.deliver("{".into()),
        Err(PsychoScriptError::InvalidInput { .. })
    ));
}

#[test]
fn sleeps() {
    let (run, rx) = start_run(LiveOptions::default());
    let start = Instant::now();
    run.deliver(r#"{"type":"sleep","ms":40}"#.into()).unwrap();
    let slept = post(&rx);
    assert!(start.elapsed() >= Duration::from_millis(40));
    assert!(slept["took"].as_f64().unwrap() >= 40.0, "{slept}");
    run.stop();
}

#[test]
fn infinite_and_huge_sleeps_do_not_panic_and_stop_cleanly() {
    for expr in ["Infinity", "1e300", "1e22"] {
        let source = format!(
            r#"__host.post("ready"); await __host.sleep({expr}); __host.post("unreachable")"#
        );
        let program = Program::new(source, "__input".into()).unwrap();
        let (h, rx) = handler();
        let run = program
            .start_live("null".into(), h, LiveOptions::default(), None, None)
            .unwrap();
        assert_eq!(post(&rx), "ready");
        std::thread::sleep(Duration::from_millis(20));
        run.pause().unwrap();
        let snap = run.snapshot().unwrap();
        run.resume().unwrap();
        run.stop();
        assert!(matches!(next(&rx), Event::Exit(LiveExit::Stopped)));

        let (h2, rx2) = handler();
        let restored = LiveRun::restore(
            snap,
            h2,
            "__input".into(),
            LiveOptions::default(),
            None,
            None,
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(20));
        restored.stop();
        assert!(matches!(next(&rx2), Event::Exit(LiveExit::Stopped)));
    }
}

#[test]
fn huge_slice_budget_ms_does_not_panic() {
    let program = Program::new(r#"__host.post("ok"); 42"#.into(), "__input".into()).unwrap();
    let (h, rx) = handler();
    let _run = program
        .start_live(
            "null".into(),
            h,
            LiveOptions {
                slice_budget_ms: u64::MAX,
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
    assert_eq!(post(&rx), "ok");
    assert!(matches!(
        next(&rx),
        Event::Exit(LiveExit::Finished { ref result_json }) if result_json == "42"
    ));
}

#[test]
fn errors_and_budgets() {
    let (run, rx) = start_run(LiveOptions {
        slice_budget_ms: 30,
        ..Default::default()
    });
    let start = Instant::now();
    run.deliver(r#"{"type":"spin"}"#.into()).unwrap();
    match next(&rx) {
        Event::Exit(LiveExit::Failed {
            error: PsychoScriptError::SliceBudget { budget_ms: 30, .. },
        }) => {}
        other => panic!("{other:?}"),
    }
    assert!(start.elapsed() < Duration::from_secs(2));

    let (run, rx) = start_run(LiveOptions::default());
    run.deliver(r#"{"type":"throw"}"#.into()).unwrap();
    match next(&rx) {
        Event::Exit(LiveExit::Failed {
            error: PsychoScriptError::Runtime { reason, .. },
        }) => assert!(reason.contains("bad frame")),
        other => panic!("{other:?}"),
    }
    drop(run);

    let (run, rx) = start_run(LiveOptions::default());
    run.deliver(r#"{"type":"flood"}"#.into()).unwrap();
    let mut posts = 0;
    // The runner has no post rate (a widget's is its encoder's): all 301, no warning.
    while let Ok(event) = rx.recv_timeout(Duration::from_millis(300)) {
        match event {
            Event::Post(_) => posts += 1,
            Event::Warning(w) => panic!("{w}"),
            Event::Exit(e) => panic!("{e:?}"),
        }
    }
    assert_eq!(posts, 301);
    run.stop();
    assert!(matches!(next(&rx), Event::Exit(LiveExit::Stopped)));
}

#[test]
fn stops() {
    // Waiting.
    let (run, rx) = start_run(LiveOptions::default());
    run.stop();
    assert!(matches!(next(&rx), Event::Exit(LiveExit::Stopped)));
    // Computing, with a budget too large to end it first.
    let (run, rx) = start_run(LiveOptions {
        slice_budget_ms: 60_000,
        ..Default::default()
    });
    run.deliver(r#"{"type":"spin"}"#.into()).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    run.stop();
    assert!(matches!(next(&rx), Event::Exit(LiveExit::Stopped)));
    // Dropped.
    let (run, rx) = start_run(LiveOptions::default());
    drop(run);
    assert!(matches!(next(&rx), Event::Exit(LiveExit::Stopped)));
}

#[test]
fn pauses_and_resumes() {
    let (run, rx) = start_run(LiveOptions::default());
    run.deliver(r#"{"type":"frame","at":1}"#.into()).unwrap();
    assert_eq!(post(&rx)["frames"], 1);
    assert!(matches!(
        run.snapshot(),
        Err(PsychoScriptError::InvalidState { .. })
    ));
    run.pause().unwrap();
    assert!(!run.is_running());
    // Held while paused, received after `resumed`.
    run.deliver(r#"{"type":"frame","at":2}"#.into()).unwrap();
    assert!(rx.recv_timeout(Duration::from_millis(60)).is_err());
    run.resume().unwrap();
    let resumed = post(&rx);
    assert_eq!(resumed["type"], "resumed");
    assert!(resumed["pausedMs"].as_f64().unwrap() >= 60.0, "{resumed}");
    assert_eq!(post(&rx)["frames"], 2);

    // A sleep paused halfway takes the rest after resuming, and now() doesn't count the pause.
    run.deliver(r#"{"type":"sleep","ms":100}"#.into()).unwrap();
    std::thread::sleep(Duration::from_millis(40));
    run.pause().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let at = Instant::now();
    run.resume().unwrap();
    // The program waits in `sleep`, not `receive`: it gets `resumed` after waking.
    let slept = post(&rx);
    let took = slept["took"].as_f64().unwrap();
    assert!((100.0..160.0).contains(&took), "{slept}");
    assert!(
        at.elapsed() < Duration::from_millis(120),
        "{:?}",
        at.elapsed()
    );
    assert_eq!(post(&rx)["type"], "resumed");

    // Suspended to a snapshot, resumed here, and restored elsewhere.
    run.pause().unwrap();
    let bytes = run.snapshot().unwrap();
    assert!(!run.is_running());
    assert_eq!(run.snapshot().unwrap(), bytes);
    run.resume().unwrap();
    assert_eq!(post(&rx)["type"], "resumed");
    run.deliver(r#"{"type":"frame","at":3}"#.into()).unwrap();
    assert_eq!(post(&rx)["frames"], 3);
    run.stop();
    assert!(matches!(next(&rx), Event::Exit(LiveExit::Stopped)));

    let (h, rx) = handler();
    let restored = LiveRun::restore(
        bytes,
        h,
        "__input".into(),
        LiveOptions::default(),
        None,
        None,
    )
    .unwrap();
    assert_eq!(post(&rx)["type"], "resumed");
    restored
        .deliver(r#"{"type":"frame","at":9}"#.into())
        .unwrap();
    assert_eq!(
        post(&rx),
        serde_json::json!({ "type": "draw", "frames": 3, "at": 9 })
    );
    restored.deliver(r#"{"type":"done"}"#.into()).unwrap();
    assert!(matches!(next(&rx), Event::Exit(LiveExit::Finished { .. })));
    assert!(matches!(
        LiveRun::restore(
            b"nope".to_vec(),
            handler().0,
            "__input".into(),
            LiveOptions::default(),
            None,
            None
        ),
        Err(PsychoScriptError::Snapshot { .. })
    ));
}

type Answer = Box<dyn Fn(&FetchRequest) -> Result<FetchResponse, String> + Send + Sync>;

/// A transport answering from a function, after a delay, and recording what it was asked.
struct Fake {
    answer: Answer,
    delay: Duration,
    seen: Mutex<Vec<FetchRequest>>,
}

impl FetchTransport for Fake {
    fn start(&self, request: FetchRequest, completion: Arc<FetchCompletion>) {
        let answer = (self.answer)(&request);
        self.seen.lock().unwrap().push(request);
        let delay = self.delay;
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            match answer {
                Ok(r) => completion.succeed(r),
                Err(m) => completion.fail(m),
            }
        });
    }
    fn cancel(&self, _id: u64) {}
}

fn ok(status: u16, headers: &[(&str, &str)], body: &[u8]) -> FetchResponse {
    FetchResponse {
        status,
        headers: headers
            .iter()
            .map(|(n, v)| HttpHeader {
                name: (*n).into(),
                value: (*v).into(),
            })
            .collect(),
        body: body.to_vec(),
        remote_address: Some("93.184.215.14".into()),
    }
}

fn start_fetching(hosts: Option<&[&str]>, fake: Arc<Fake>) -> (Arc<LiveRun>, Receiver<Event>) {
    let program = Program::new(LOOP.into(), "__input".into()).unwrap();
    let (h, rx) = handler();
    let options = LiveOptions {
        https_hosts: hosts.map(|h| h.iter().map(|s| s.to_string()).collect()),
        ..Default::default()
    };
    let run = program
        .start_live(r#"{"n":1}"#.into(), h, options, Some(fake), None)
        .unwrap();
    post(&rx);
    (run, rx)
}

/// The program's post of its fetch's outcome; a denial is told to the app too, once, just before (`on_warning`).
fn fetch(run: &LiveRun, rx: &Receiver<Event>, request: serde_json::Value) -> serde_json::Value {
    run.deliver(serde_json::json!({ "type": "fetch", "request": request }).to_string())
        .unwrap();
    let mut warnings = Vec::new();
    let got = loop {
        match next(rx) {
            Event::Warning(w) => warnings.push(w),
            Event::Post(v) => break v,
            other => panic!("expected a post, got {other:?}"),
        }
    };
    match got["kind"] == "CapabilityDenied" {
        true => assert_eq!(
            warnings,
            [format!(
                "CapabilityDenied: {}",
                got["message"].as_str().unwrap()
            )]
        ),
        false => assert!(warnings.is_empty(), "{warnings:?}"),
    }
    got
}

#[test]
fn fetches() {
    let fake = Arc::new(Fake {
        answer: Box::new(|r| {
            Ok(match r.url.as_str() {
                "https://93.184.215.14/hop" => ok(302, &[("Location", "/data")], b""),
                "https://93.184.215.14/inside" => {
                    ok(307, &[("Location", "https://10.0.0.1/")], b"")
                }
                "https://93.184.215.14/away" => ok(301, &[("Location", "https://1.1.1.1/")], b""),
                "https://93.184.215.14/bytes" => ok(200, &[], &[0xff, 0x00, 0x10]),
                "https://93.184.215.14/private" => FetchResponse {
                    remote_address: Some("192.168.1.2".into()),
                    ..ok(200, &[], b"")
                },
                _ => ok(
                    200,
                    &[
                        ("Content-Type", "application/json"),
                        ("Set-Cookie", "a=b"),
                        ("X-A", "1"),
                        ("x-a", "2"),
                    ],
                    br#"{"ok":true}"#,
                ),
            })
        }),
        delay: Duration::from_millis(5),
        seen: Mutex::new(Vec::new()),
    });
    let host = "93.184.215.14";
    let (run, rx) = start_fetching(Some(&[host]), fake.clone());
    let got = fetch(
        &run,
        &rx,
        serde_json::json!({ "url": "https://93.184.215.14/data", "method": "post", "headers": { "Cookie": "x", "X-Key": "k" }, "body": "hi" }),
    );
    assert_eq!(got["response"]["status"], 200, "{got}");
    assert_eq!(got["response"]["body"], r#"{"ok":true}"#);
    assert_eq!(
        got["response"]["headers"],
        serde_json::json!({ "content-type": "application/json", "x-a": "1, 2" })
    );
    let seen = fake.seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        (seen.method.as_str(), seen.body.as_deref()),
        ("POST", Some(&b"hi"[..]))
    );
    assert_eq!(
        seen.headers,
        [HttpHeader {
            name: "x-key".into(),
            value: "k".into()
        }]
    );

    let hop = fetch(
        &run,
        &rx,
        serde_json::json!({ "url": "https://93.184.215.14/hop" }),
    );
    assert_eq!(
        hop["response"]["url"], "https://93.184.215.14/data",
        "{hop}"
    );
    assert_eq!(
        fetch(
            &run,
            &rx,
            serde_json::json!({ "url": "https://93.184.215.14/bytes" })
        )["response"]["body64"],
        "/wAQ"
    );
    let kind = |request: serde_json::Value| {
        fetch(&run, &rx, request)["kind"]
            .as_str()
            .unwrap_or("none")
            .to_owned()
    };
    assert_eq!(
        kind(serde_json::json!({ "url": "https://93.184.215.14/inside" })),
        "CapabilityDenied"
    );
    assert_eq!(
        kind(serde_json::json!({ "url": "https://93.184.215.14/away" })),
        "CapabilityDenied"
    );
    assert_eq!(
        kind(serde_json::json!({ "url": "https://93.184.215.14/private" })),
        "CapabilityDenied"
    );
    assert_eq!(
        kind(serde_json::json!({ "url": "http://93.184.215.14/data" })),
        "CapabilityDenied"
    );
    assert_eq!(
        kind(serde_json::json!({ "url": "https://1.1.1.1/data" })),
        "CapabilityDenied"
    );
    assert_eq!(
        kind(serde_json::json!({ "url": "https://93.184.215.14/data", "method": "TRACE" })),
        "CapabilityDenied"
    );
    assert_eq!(
        kind(
            serde_json::json!({ "url": "https://93.184.215.14/data", "method": "POST", "body": "x".repeat(300_000) })
        ),
        "TooLarge"
    );

    run.stop();

    // Four in flight at most, and ten a second.
    let (run, rx) = start_fetching(Some(&[host]), fake.clone());
    run.deliver(
        serde_json::json!({ "type": "fetch5", "request": { "url": "https://93.184.215.14/data" } })
            .to_string(),
    )
    .unwrap();
    assert_eq!(
        post(&rx)["kinds"],
        serde_json::json!(["ok", "ok", "ok", "ok", "RateLimited"])
    );
    let kind = |request: serde_json::Value| {
        fetch(&run, &rx, request)["kind"]
            .as_str()
            .unwrap_or("none")
            .to_owned()
    };
    for _ in 0..6 {
        assert_eq!(
            kind(serde_json::json!({ "url": "https://93.184.215.14/data" })),
            "none"
        );
    }
    assert_eq!(
        kind(serde_json::json!({ "url": "https://93.184.215.14/data" })),
        "RateLimited"
    );
    run.stop();

    // Held while paused, and no snapshot while in flight.
    let slow = Arc::new(Fake {
        answer: Box::new(|_| Ok(ok(200, &[], b"slow"))),
        delay: Duration::from_millis(60),
        seen: Mutex::new(Vec::new()),
    });
    let (run, rx) = start_fetching(Some(&["*"]), slow);
    run.deliver(
        serde_json::json!({ "type": "fetch", "request": { "url": "https://93.184.215.14/data" } })
            .to_string(),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(20));
    run.pause().unwrap();
    assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());
    let snap = run.snapshot();
    assert!(
        matches!(snap, Err(PsychoScriptError::Snapshot { .. })),
        "{snap:?}"
    );
    run.resume().unwrap();
    assert_eq!(post(&rx)["response"]["body"], "slow");
    assert_eq!(post(&rx)["type"], "resumed");
    assert_eq!(
        fetch(
            &run,
            &rx,
            serde_json::json!({ "url": "https://127.0.0.1/" })
        )["kind"],
        "CapabilityDenied"
    );
    assert_eq!(
        fetch(
            &run,
            &rx,
            serde_json::json!({ "url": "https://localhost/" })
        )["kind"],
        "CapabilityDenied"
    );
    run.stop();

    // No capability.
    let (run, rx) = start_fetching(None, fake);
    assert_eq!(
        fetch(
            &run,
            &rx,
            serde_json::json!({ "url": "https://93.184.215.14/data" })
        )["kind"],
        "CapabilityDenied"
    );
    assert!(
        is_public_address("8.8.8.8".into())
            && !is_public_address("10.1.2.3".into())
            && !is_public_address("::1".into())
    );
    assert!(
        !is_public_address("fe80::1".into())
            && !is_public_address("::ffff:192.168.0.1".into())
            && !is_public_address("100.64.0.1".into())
    );
}

fn start_source(source: &str, options: LiveOptions) -> (Arc<LiveRun>, Receiver<Event>) {
    let program = Program::new(source.into(), "__input".into()).unwrap();
    let (h, rx) = handler();
    (
        program
            .start_live("null".into(), h, options, None, None)
            .unwrap(),
        rx,
    )
}

#[test]
fn waiting_on_a_call_already_pending_isnt_computing() {
    // After the race the program waits on the receive it started before: no new host call to poll.
    let source = r#"const r = __host.receive(); await Promise.race([r, __host.sleep(20)]); __host.post("raced"); return await r"#;
    let (run, rx) = start_source(source, LiveOptions::default());
    assert_eq!(post(&rx), "raced");
    std::thread::sleep(Duration::from_millis(300));
    run.deliver(r#"{"x":1}"#.into()).unwrap();
    match next(&rx) {
        Event::Exit(LiveExit::Finished { result_json }) => assert_eq!(result_json, r#"{"x":1}"#),
        other => panic!("{other:?}"),
    }
}

#[test]
fn computing_after_starting_a_call_counts() {
    let (_run, rx) = start_source(
        "__host.sleep(1000); await null; while (true) {}",
        LiveOptions {
            slice_budget_ms: 30,
            ..Default::default()
        },
    );
    let start = Instant::now();
    match next(&rx) {
        Event::Exit(LiveExit::Failed {
            error: PsychoScriptError::SliceBudget { .. },
        }) => {}
        other => panic!("{other:?}"),
    }
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn local_network_in_dev_mode() {
    let local = || {
        Arc::new(Fake {
            answer: Box::new(|r| {
                let remote = if r.url.contains("93.184.215.14") {
                    "93.184.215.14"
                } else {
                    "127.0.0.1"
                };
                Ok(FetchResponse {
                    remote_address: Some(remote.into()),
                    ..ok(200, &[], b"local")
                })
            }),
            delay: Duration::from_millis(1),
            seen: Mutex::new(Vec::new()),
        })
    };
    let kind = |run: &LiveRun, rx: &Receiver<Event>, url: &str| {
        let got = fetch(run, rx, serde_json::json!({ "url": url }));
        got["kind"].as_str().map_or_else(
            || got["response"]["body"].as_str().unwrap_or("?").to_owned(),
            str::to_owned,
        )
    };
    // Off: no local destinations, no http.
    let (run, rx) = start_fetching(Some(&["localhost:4097", "127.0.0.1"]), local());
    assert_eq!(kind(&run, &rx, "https://127.0.0.1/x"), "CapabilityDenied");
    assert_eq!(
        kind(&run, &rx, "https://localhost:4097/x"),
        "CapabilityDenied"
    );
    assert_eq!(
        kind(&run, &rx, "http://localhost:4097/x"),
        "CapabilityDenied"
    );
    run.stop();

    // On: local destinations and http to them, for declared hosts and ports.
    let fake = local();
    let program = Program::new(LOOP.into(), "__input".into()).unwrap();
    let (h, rx) = handler();
    let options = LiveOptions {
        https_hosts: Some(vec![
            "localhost:4097".into(),
            "127.0.0.1".into(),
            "93.184.215.14".into(),
        ]),
        allow_local_network: true,
        ..Default::default()
    };
    let run = program
        .start_live("{}".into(), h, options, Some(fake.clone()), None)
        .unwrap();
    post(&rx);
    assert_eq!(kind(&run, &rx, "http://localhost:4097/x"), "local");
    let seen = fake.seen.lock().unwrap().last().cloned().unwrap();
    assert!(
        seen.addresses
            .iter()
            .all(|a| a == "127.0.0.1" || a == "::1")
            && !seen.addresses.is_empty(),
        "{:?}",
        seen.addresses
    );
    assert_eq!(kind(&run, &rx, "https://127.0.0.1:8443/x"), "local");
    assert_eq!(
        kind(&run, &rx, "http://localhost:5000/x"),
        "CapabilityDenied"
    );
    assert_eq!(
        kind(&run, &rx, "http://93.184.215.14/x"),
        "CapabilityDenied"
    );
    assert_eq!(kind(&run, &rx, "https://93.184.215.14/x"), "local");
    run.stop();
}

#[test]
fn caps_the_heap() {
    let source = "const a = []; while (true) { a.push(new Array(1000).fill(a.length)); await __host.sleep(0) }";
    let (_run, rx) = start_source(
        source,
        LiveOptions {
            max_heap_bytes: Some(2 << 20),
            ..Default::default()
        },
    );
    match next(&rx) {
        Event::Exit(LiveExit::Failed {
            error: PsychoScriptError::MemoryLimitExceeded { max_heap_bytes, .. },
        }) => {
            assert_eq!(max_heap_bytes, 2 << 20)
        }
        other => panic!("{other:?}"),
    }
}

/// Records each `on_posts` call.
struct Batches(Mutex<Sender<Vec<String>>>);

impl LiveHandler for Batches {
    fn on_posts_bytes(&self, _messages: Vec<Vec<u8>>) {}
    fn on_posts(&self, messages_json: Vec<String>) {
        let _ = self.0.lock().unwrap().send(messages_json);
    }
    fn on_warning(&self, _message: String) {}
    fn on_gpu_canvas(&self, _key: Option<String>, _state: GpuCanvasState) {}
    fn on_exit(&self, _exit: LiveExit) {}
}

#[test]
fn posts_of_one_wake_up_arrive_together() {
    let source = r#"
__host.post("hello")
const pending = __host.receive()
await __host.sleep(5)
__host.post("waiting on a call started before")
await pending
while (true) {
  const m = await __host.receive()
  for (let i = 0; i < m.n; i++) __host.post(i)
  if (m.n === 0) return "bye"
}
"#;
    let program = Program::new(source.into(), "__input".into()).unwrap();
    let (tx, rx) = channel();
    let run = program
        .start_live(
            "null".into(),
            Box::new(Batches(Mutex::new(tx))),
            LiveOptions::default(),
            None,
            None,
        )
        .unwrap();
    let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(next(), [r#""hello""#]);
    assert_eq!(next(), [r#""waiting on a call started before""#]);
    run.deliver(r#"{"n":0,"first":true}"#.into()).unwrap();
    run.deliver(r#"{"n":3}"#.into()).unwrap();
    assert_eq!(next(), ["0", "1", "2"]);
    run.deliver(r#"{"n":2}"#.into()).unwrap();
    assert_eq!(next(), ["0", "1"]);
}

/// Takes 100 ms over every batch of posts, as an app doing heavy work in its callback (compiling a shader) would.
struct Slow(Mutex<Sender<Vec<String>>>);

impl LiveHandler for Slow {
    fn on_posts_bytes(&self, _messages: Vec<Vec<u8>>) {}
    fn on_posts(&self, messages_json: Vec<String>) {
        std::thread::sleep(Duration::from_millis(100));
        let _ = self.0.lock().unwrap().send(messages_json);
    }
    fn on_warning(&self, _message: String) {}
    fn on_gpu_canvas(&self, _key: Option<String>, _state: GpuCanvasState) {}
    fn on_exit(&self, exit: LiveExit) {
        let _ = self.0.lock().unwrap().send(vec![format!("exit {exit:?}")]);
    }
}

#[test]
fn time_in_host_callbacks_isnt_computing() {
    // A light frame loop, as a game: a little arithmetic, a render post, then a wait on a call it already started
    // (the prelude's `widget.frame()`), so the posts are handed over while the program is between runs.
    let light = r#"
let pending = __host.receive()
while (true) {
  const m = await pending
  pending = __host.receive()
  let x = 0
  for (let i = 0; i < 200; i++) x += Math.sin(i * m.t)
  __host.post({ type: "render", x, now: __host.now() })
  __host.post({ type: "frame" })
}
"#;
    let program = Program::new(light.into(), "__input".into()).unwrap();
    let (tx, rx) = channel();
    let run = program
        .start_live(
            "null".into(),
            Box::new(Slow(Mutex::new(tx))),
            LiveOptions::default(),
            None,
            None,
        )
        .unwrap();
    for t in 0..6 {
        run.deliver(format!(r#"{{"t":{t}}}"#)).unwrap();
        let batch = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(batch.len(), 2, "{batch:?}");
    }
    assert!(run.is_running());
    run.stop();

    // A real busy loop is still stopped, slow callbacks or not.
    let busy = Program::new(
        r#"__host.post("start"); await __host.sleep(1); while (true) {}"#.into(),
        "__input".into(),
    )
    .unwrap();
    let (tx, rx) = channel();
    let _run = busy
        .start_live(
            "null".into(),
            Box::new(Slow(Mutex::new(tx))),
            LiveOptions::default(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        [r#""start""#]
    );
    let exit = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(exit[0].contains("SliceBudget"), "{exit:?}");
}

/// A frame loop: each message costs some compute (`m.work` iterations), then the program waits again.
const WORK: &str = r#"
// As the widget prelude does, the next receive is started before the work, and the wait is on that pending call.
let next = __host.receive()
while (true) {
  const m = await next
  next = __host.receive()
  if (m.spin) while (true) {}
  let x = 0
  for (let i = 0; i < (m.work ?? 0); i++) x += Math.sqrt(i)
  __host.post({ type: m.type ?? "done", x: x > 0 })
}
"#;

fn exited(rx: &Receiver<Event>, within: Duration) -> Option<LiveExit> {
    let until = Instant::now() + within;
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(Event::Exit(exit)) => return Some(exit),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
    None
}

/// How much `WORK` takes about `ms` of compute here (debug builds are slow).
fn calibrate(run: &LiveRun, rx: &Receiver<Event>, ms: u64) -> u64 {
    let mut work = 1_000u64;
    loop {
        let t = Instant::now();
        run.deliver(format!(r#"{{"work":{work}}}"#)).unwrap();
        assert!(matches!(next(rx), Event::Post(_)));
        let took = t.elapsed();
        if took >= Duration::from_millis(5) {
            return (work as f64 * ms as f64 / (took.as_secs_f64() * 1000.0)) as u64;
        }
        work *= 2;
    }
}

#[test]
fn paused_at_rest_isnt_stopped() {
    // Paused while it computes, so it reaches its next wait while paused: that's rest, not compute.
    let (run, rx) = start_source(WORK, LiveOptions::default());
    let work = calibrate(&run, &rx, 15);
    // Paused at different points of the stretch, including right as it ends.
    for wait in [0, 3, 8, 12, 14, 15, 16, 20] {
        run.deliver(format!(r#"{{"work":{work}}}"#)).unwrap();
        std::thread::sleep(Duration::from_millis(wait));
        run.pause().unwrap();
        assert!(
            exited(&rx, Duration::from_millis(200)).is_none(),
            "stopped while paused at rest ({wait} ms in)"
        );
        run.resume().unwrap();
    }
    run.deliver(r#"{"type":"alive"}"#.into()).unwrap();
    loop {
        match next(&rx) {
            Event::Post(p) if p["type"] == "alive" => break,
            Event::Exit(exit) => panic!("{exit:?}"),
            _ => {}
        }
    }
    assert!(run.is_running());
}

#[test]
fn busy_while_paused_is_stopped() {
    let (run, rx) = start_source(WORK, LiveOptions::default());
    run.deliver(r#"{"spin":true}"#.into()).unwrap();
    // Paused once the run took the message and spins; a pause that came first holds it: resume and pause again.
    let mut exit = None;
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(5));
        run.pause().unwrap();
        // 50 ms of its own CPU time, however loaded the machine.
        exit = exited(&rx, Duration::from_secs(2));
        if exit.is_some() {
            break;
        }
        run.resume().unwrap();
    }
    match exit {
        Some(LiveExit::Failed {
            error: PsychoScriptError::SliceBudget { .. },
        }) => {}
        other => panic!("{other:?}"),
    }
}

#[test]
fn resume_restarts_the_budget() {
    // At rest through a pause longer than the budget, then about 30 ms of compute right after resuming: within its
    // own 50 ms, so not stopped (it would be if the budget counted from the pause).
    let (run, rx) = start_source(WORK, LiveOptions::default());
    let work = calibrate(&run, &rx, 30);
    run.deliver(format!(r#"{{"work":{work}}}"#)).unwrap();
    assert!(matches!(next(&rx), Event::Post(_)));
    run.pause().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    run.deliver(format!(r#"{{"work":{work},"type":"after"}}"#))
        .unwrap();
    run.resume().unwrap();
    loop {
        match next(&rx) {
            Event::Post(p) if p["type"] == "after" => break,
            Event::Exit(exit) => panic!("{exit:?}"),
            _ => {}
        }
    }
    assert!(exited(&rx, Duration::from_millis(150)).is_none());
}

/// The slice budget counts the run thread's CPU time: a thread the OS doesn't schedule isn't computing. With the run's
/// thread sharing one CPU with seven spinning threads, a few ms of compute takes ~8 times as long in wall time and
/// finishes, while a loop that never waits is still stopped.
#[cfg(target_os = "linux")]
#[test]
fn time_the_thread_isnt_scheduled_doesnt_count_against_the_slice() {
    use std::sync::atomic::{AtomicBool, Ordering};

    const COMPUTE: &str = r#"
      const { n, spin } = __input()
      let x = 0
      for (let i = 0; i < n; i++) x += i % 7
      __host.post({ x })
      if (spin) while (true) {}
      await __host.receive()
    "#;
    let program = Arc::new(Program::new(COMPUTE.into(), "__input".into()).unwrap());
    let run = |n: u64, spin: bool| {
        let (h, rx) = handler();
        let options = LiveOptions {
            slice_budget_ms: 50,
            ..LiveOptions::default()
        };
        let input = serde_json::json!({ "n": n, "spin": spin }).to_string();
        let run = program.start_live(input, h, options, None, None).unwrap();
        (run, rx)
    };
    // About 10 ms of compute, in this thread's CPU time (whatever else loads the machine): the loop alone, run here. A
    // live run takes more (up to several times as much in debug builds), still within the 50 ms.
    let cpu = || {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: a valid out pointer.
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
        Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
    };
    let alone = |n: u64| {
        let source = format!("let x = 0\nfor (let i = 0; i < {n}; i++) x += i % 7\nreturn x");
        let p = Program::new(source, "__input".into()).unwrap();
        let start = cpu();
        p.run("null".into(), Default::default()).unwrap();
        cpu() - start
    };
    let mut n = 1_000u64;
    loop {
        let took = alone(n);
        if took >= Duration::from_millis(10) {
            break;
        }
        n = (n as f64 * 10.0 / (took.as_secs_f64() * 1000.0).max(0.1)).max(n as f64 * 2.0) as u64;
    }

    // The shared timer thread exists before this thread is pinned (else it would start pinned, with the spinners).
    let (r, rx) = run(1, false);
    post(&rx);
    r.stop();
    // This thread, and the threads it starts (the run's, the spinners), on one CPU.
    // SAFETY: a zeroed cpu_set_t is a valid empty set; the calls get valid pointers and its size.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(0, &mut set);
        assert_eq!(
            libc::sched_setaffinity(0, std::mem::size_of_val(&set), &set),
            0
        );
    }
    let done = Arc::new(AtomicBool::new(false));
    let spinners: Vec<_> = (0..7)
        .map(|_| {
            let done = done.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
            })
        })
        .collect();

    let started = Instant::now();
    let (r, rx) = run(n, false);
    let event = next(&rx);
    let took = started.elapsed();
    r.stop();
    assert!(matches!(event, Event::Post(_)), "{event:?} after {took:?}");
    assert!(took > Duration::from_millis(50), "not contended: {took:?}");

    let (_r, rx) = run(n, true);
    assert!(matches!(next(&rx), Event::Post(_)));
    let exit = next(&rx);
    assert!(
        matches!(
            exit,
            Event::Exit(LiveExit::Failed {
                error: PsychoScriptError::SliceBudget { .. }
            })
        ),
        "{exit:?}"
    );

    done.store(true, Ordering::Relaxed);
    for s in spinners {
        s.join().unwrap();
    }
}

/// Runs without an encoder have psychoscript's typed arrays too: they are always on.
#[test]
fn live_runs_without_an_encoder_have_typed_arrays() {
    let (run, rx) = start_source(
        "__host.post([typeof ArrayBuffer, typeof Float32Array, typeof Uint8Array])\nawait __host.receive()",
        LiveOptions::default(),
    );
    assert_eq!(
        post(&rx),
        serde_json::json!(["function", "function", "function"])
    );
    run.stop();
}

/// A fetch the crate denies, uncaught, fails the run with its kind at the program's `fetch` call; with
/// `program_lines`, a call the host's code makes is at the program's line that called it.
#[test]
fn an_uncaught_fetch_denial_has_its_kind_at_the_programs_line() {
    let host = "const get = (url) => __host.fetch({ url })\n";
    for (source, options, at) in [
        (
            "const url = \"https://example.com/\"\n  await __host.fetch({ url })".to_owned(),
            LiveOptions::default(),
            (2, 9),
        ),
        (
            format!("{host}const url = \"https://example.com/\"\n  await get(url)"),
            LiveOptions {
                program_lines: Some(psychoscript_mobile::ProgramLines { first: 2, last: 3 }),
                ..Default::default()
            },
            (3, 9),
        ),
    ] {
        let program = Program::new(source, "__input".into()).unwrap();
        let (h, rx) = handler();
        let _run = program
            .start_live("null".into(), h, options, None, None)
            .unwrap();
        let exit = loop {
            match next(&rx) {
                Event::Exit(exit) => break exit,
                Event::Warning(_) => {}
                other => panic!("expected the exit, got {other:?}"),
            }
        };
        let LiveExit::Failed {
            error:
                PsychoScriptError::Runtime {
                    kind,
                    reason,
                    line,
                    column,
                },
        } = exit
        else {
            panic!("a program error, got {exit:?}")
        };
        assert_eq!(
            (kind.as_str(), line.zip(column)),
            ("CapabilityDenied", Some(at)),
            "{reason}"
        );
        assert!(
            reason.contains("this widget has no https capability"),
            "{reason}"
        );
    }
}

#[test]
fn fetch_rejects_embedded_ipv4_and_reserved_ipv6_addresses() {
    for blocked in [
        // RFC 6052 well-known NAT64 prefix embedding non-public IPv4
        "64:ff9b::127.0.0.1",
        "64:ff9b::10.0.0.1",
        "64:ff9b::169.254.169.254",
        // RFC 8215 local-use NAT64 prefix and other non-well-known 64:ff9b:: addresses
        "64:ff9b:1::8.8.8.8",
        "64:ff9b:0:1::1",
        // 6to4 embedding non-public IPv4
        "2002:7f00:0001::1",
        "2002:a9fe:a9fe::1",
        // ISATAP (RFC 5214) embedding non-public IPv4
        "::5efe:127.0.0.1",
        "2001:4860::5efe:127.0.0.1",
        "2001:4860::200:5efe:169.254.169.254",
        // Non-globally-reachable ranges inside 2000::/3
        "2001::1",
        "2001:2::1",
        "2001:10::1",
        "2001:20::1",
        "2001:30::1",
        "2001:db8::1",
        "3fff::1",
        // Outside global unicast (0000::/8, 0100::/8, 5f00::/16, fe00::/9, ULA, site-local, multicast)
        "100::1",
        "100:0:0:1::1",
        "5f00::1",
        "fe00::1",
        "::10.0.0.1",
        "::ffff:0:127.0.0.1",
        "::ffff:0:10.0.0.1",
        "::ffff:0:8.8.8.8",
        "fc00::1",
        "fec0::1",
        "ff02::1",
    ] {
        assert!(
            !is_public_address(blocked.into()),
            "{blocked} should not be public"
        );
    }

    for allowed in [
        "2606:4700:4700::1111",
        "64:ff9b::8.8.8.8",
        "2002:0101:0101::1",
        "2002:0808:0808::1",
        // Fake-IP range used by mobile VPN/proxy apps (Surge, Clash, Shadowrocket, sing-box).
        "198.18.0.2",
        "::ffff:198.18.0.1",
        "64:ff9b::198.18.0.1",
    ] {
        assert!(
            is_public_address(allowed.into()),
            "{allowed} should remain public"
        );
    }

    let fake = Arc::new(Fake {
        answer: Box::new(|_| Ok(ok(200, &[], b"ok"))),
        seen: Default::default(),
        delay: Duration::ZERO,
    });
    let (run, rx) = start_fetching(Some(&["*"]), fake.clone());

    for url in [
        "https://[64:ff9b::169.254.169.254]/latest/meta-data/",
        "https://[64:ff9b:1::8.8.8.8]/",
        "https://[2002:7f00:0001::1]/",
        "https://[2001:4860::200:5efe:169.254.169.254]/",
        "https://[2001::1]/",
        "https://[100::1]/",
        "https://[100:0:0:1::1]/",
        "https://[5f00::1]/",
        "https://[::ffff:0:127.0.0.1]/",
    ] {
        let got = fetch(&run, &rx, serde_json::json!({ "url": url }));
        assert_eq!(got["kind"], "CapabilityDenied", "{url} -> {got:?}");
    }
    assert!(
        fake.seen.lock().unwrap().is_empty(),
        "blocked addresses must never reach transport"
    );

    // Public NAT64 destination remains reachable (required on IPv6-only cellular networks).
    let got = fetch(
        &run,
        &rx,
        serde_json::json!({ "url": "https://[64:ff9b::8.8.8.8]/ok" }),
    );
    assert_eq!(got["response"]["status"], 200, "{got:?}");

    run.stop();

    // A transport reporting a connected NAT64 address that embeds a non-public IPv4 is rejected.
    let rebind = Arc::new(Fake {
        answer: Box::new(|_| {
            let mut r = ok(200, &[], b"secret");
            r.remote_address = Some("[64:ff9b::169.254.169.254]".into());
            Ok(r)
        }),
        seen: Default::default(),
        delay: Duration::ZERO,
    });
    let (run, rx) = start_fetching(Some(&["*"]), rebind);
    let got = fetch(
        &run,
        &rx,
        serde_json::json!({ "url": "https://93.184.215.14/rebind" }),
    );
    assert_eq!(got["kind"], "CapabilityDenied", "{got:?}");
    run.stop();
}
