//! The standard library as a driver sees it: JavaScript programs run against the real host functions, a local HTTP
//! server, a temporary directory and a clock that only moves when a program sleeps.
//!
//! Every program here runs on a runtime that composes the library as an [`Extension`], so the JavaScript half is
//! compiled and interpreted once per runtime and cloned into each run. One test keeps the older shape, where the
//! host hands each run the library's globals and the program starts with [`Std::BOOT`], to show it is the same
//! library either way.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use psychoscript::{
    Extension, HostFunction, HostValue, Limits, Outcome, Program, ProgramOptions, Run, RunOutcome,
    Runtime, Snapshot, SuspendError, Suspender,
};
use psychoscript_std::{Clock, FsScope, Host, HttpScope, MemorySecrets, Part, Secrets, Std};
use serde_json::{Value, json};

#[cfg(feature = "fetch")]
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(feature = "fetch")]
use std::net::{TcpListener, TcpStream};

const START: u64 = 1_800_000_000_000;

// ---- the harness -------------------------------------------------------------------------------------------------

struct Bench {
    std: Std,
    secrets: Arc<MemorySecrets>,
    dir: PathBuf,
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A library over a fresh directory, a manual clock and the given environment.
fn bench(env: &[(&str, &str)]) -> Bench {
    let dir = std::env::temp_dir().join(format!(
        "psychoscript-std-test-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let secrets = Arc::new(MemorySecrets::new());
    let env: BTreeMap<String, String> = env
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let std = Std::new(Host {
        env: Arc::new(env),
        clock: Clock::manual(START),
        secrets: secrets.clone(),
        cwd: dir.clone(),
        user_agent: "psychoscript-std-test".to_owned(),
        ..Host::default()
    })
    .unwrap();
    Bench { std, secrets, dir }
}

/// The runtime an embedder builds: the library's clock for `Date`, and the library itself as the extension.
fn runtime_of(std: &Std) -> Runtime {
    Runtime::make()
        .clock(std.clock_provider())
        .extension(std.clone())
        .limits(Limits {
            timeout_ms: Some(30_000),
            ..Limits::default()
        })
}

impl Bench {
    fn runtime(&self) -> Runtime {
        runtime_of(&self.std)
    }

    /// Runs a program with the library and returns its value, or the message it failed with.
    ///
    /// The extension installs the library's globals before the program runs, so the program starts with its own
    /// source and nothing else.
    fn run(&self, code: &str) -> Result<Value, String> {
        self.run_with(code, json!({}))
    }

    fn run_with(&self, code: &str, bindings: Value) -> Result<Value, String> {
        let runtime = self.runtime();
        let options = ProgramOptions::new().bindings(bindings.as_object().unwrap().clone());
        let outcome = runtime.execute_with(code, &options);
        outcome
            .result
            .map(|data| data.to_json())
            .map_err(|error| error.message_lossy())
    }

    fn reveal(&self, text: &str) -> String {
        String::from_utf8(self.secrets.reveal(text.as_bytes()).unwrap().bytes.to_vec()).unwrap()
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        // The directory is under the system's temporary one either way.
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

// ---- suspending a run from another thread ------------------------------------------------------------------------

/// A one-shot latch a synchronous host function marks and a test thread waits on; while it is not released the host
/// global that reads it is true, so a program busy-waits at a safe point for its suspender.
#[derive(Clone, Default)]
struct Gate {
    inner: Arc<(Mutex<GateState>, Condvar)>,
}

#[derive(Default)]
struct GateState {
    entered: usize,
    released: bool,
}

impl Gate {
    fn mark(&self) {
        let (m, c) = &*self.inner;
        m.lock().unwrap().entered += 1;
        c.notify_all();
    }

    fn wait_entered(&self, n: usize) {
        let (m, c) = &*self.inner;
        let mut s = m.lock().unwrap();
        while s.entered < n {
            s = c.wait_timeout(s, Duration::from_millis(10)).unwrap().0;
        }
    }

    fn release(&self) {
        let (m, c) = &*self.inner;
        m.lock().unwrap().released = true;
        c.notify_all();
    }

    #[cfg(feature = "fetch")]
    fn wait_released(&self) {
        let (m, c) = &*self.inner;
        let mut s = m.lock().unwrap();
        while !s.released {
            s = c.wait_timeout(s, Duration::from_millis(10)).unwrap().0;
        }
    }

    fn held(&self) -> bool {
        !self.inner.0.lock().unwrap().released
    }
}

/// The host globals `mark<suffix>()` and `held<suffix>()` a program under test uses: the mark tells the test it got
/// where it wanted, and held keeps it spinning there until the test lets it go.
fn suspend_globals(gate: Gate, suffix: &str) -> Vec<(String, HostValue)> {
    let marking = gate.clone();
    let holding = gate;
    vec![
        (
            format!("mark{suffix}"),
            HostFunction::new(move |_, _| {
                marking.mark();
                HostValue::Undefined
            })
            .into(),
        ),
        (
            format!("held{suffix}"),
            HostFunction::new(move |_, _| HostValue::Bool(holding.held())).into(),
        ),
    ]
}

/// Adds the gates' `mark`/`held` host globals to `rt`, made fresh for each run.
fn with_gates(rt: Runtime, gates: &[(&'static str, Gate)]) -> Runtime {
    let gates: Vec<(&'static str, Gate)> = gates.to_vec();
    rt.globals(move |_| {
        gates
            .iter()
            .flat_map(|(suffix, gate)| suspend_globals(gate.clone(), suffix))
            .collect::<Vec<_>>()
    })
}

/// Whether a refusal is only the test's own gate call being on the stack: a run that busy-waits through a host
/// function is momentarily not at a safe point, so the suspend is asked again.
fn only_gate_calls(error: &SuspendError) -> bool {
    !error.running.is_empty()
        && error
            .running
            .iter()
            .all(|call| matches!(call.path.as_str(), "mark" | "held" | "mark2" | "held2"))
}

/// Suspends the run, asking again while its busy-wait's own host call is what keeps it from a safe point.
fn suspend_retrying(suspender: &Suspender) -> Result<RunOutcome, SuspendError> {
    for _ in 0..1_000_000 {
        match suspender.suspend(None) {
            Err(error) if only_gate_calls(&error) => thread::yield_now(),
            other => return other,
        }
    }
    panic!("the run never reached a safe point");
}

/// Runs `program` on this thread while `during` drives its suspender on another, returning the run's outcome and what
/// `during` answered.
fn drive<T: Send>(program: Program, during: impl FnOnce(Suspender) -> T + Send) -> (RunOutcome, T) {
    let suspender = program.suspender();
    thread::scope(|s| {
        let handle = s.spawn(move || during(suspender));
        let outcome = program.run_resumable().expect("not interrupted");
        (outcome, handle.join().expect("the suspender's thread"))
    })
}

/// Suspends the run once the gate's mark was reached, releasing the gate afterwards.
fn suspend_run(rt: &Runtime, gate: &Gate, code: &str, run_id: &str) -> Snapshot {
    let program = rt.program(code, &ProgramOptions::new().run_id(run_id));
    let (outcome, answer) = drive(program, {
        let gate = gate.clone();
        move |suspender| {
            gate.wait_entered(1);
            let reply = suspend_retrying(&suspender);
            gate.release();
            reply
        }
    });
    let state = match outcome {
        RunOutcome::Suspended(s) => s.state,
        RunOutcome::Done(o) => panic!("expected a suspended run, got {:?}", o.result),
    };
    match answer {
        Ok(RunOutcome::Suspended(a)) => assert_eq!(a.state, state),
        other => panic!("the suspender answered {other:?}, not a suspended run"),
    }
    state
}

/// Resumes a state through `to_bytes`/`from_bytes` and runs it to its end.
fn resume_json(rt: &Runtime, state: &Snapshot) -> Value {
    let decoded =
        psychoscript::from_bytes(&psychoscript::to_bytes(state)).expect("the state reads back");
    let outcome = rt
        .resume(&decoded)
        .unwrap_or_else(|error| panic!("the state resumes: {error}"))
        .run_resumable()
        .expect("not interrupted");
    match outcome {
        RunOutcome::Done(o) => o
            .json()
            .unwrap_or_else(|e| panic!("a value: {}", e.message_lossy())),
        RunOutcome::Suspended(_) => panic!("the resumed run suspended again"),
    }
}

fn json_of(outcome: &Outcome) -> Value {
    outcome
        .result
        .as_ref()
        .unwrap_or_else(|e| panic!("a value: {}", e.message_lossy()))
        .to_json()
}

fn assert_ok(outcome: &Outcome) {
    if let Err(error) = &outcome.result {
        panic!("expected a value, got: {}", error.message_lossy());
    }
}

// ---- a local HTTP server -----------------------------------------------------------------------------------------

#[cfg(feature = "fetch")]
#[derive(Debug, Clone, Default)]
struct Seen {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

#[cfg(feature = "fetch")]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    /// One piece is sent with a length. Several are sent as chunks, one write each.
    body: Vec<Vec<u8>>,
}

#[cfg(feature = "fetch")]
impl Reply {
    fn text(status: u16, body: &str) -> Self {
        Reply {
            status,
            headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
            body: vec![body.as_bytes().to_vec()],
        }
    }

    fn json(body: &Value) -> Self {
        Reply {
            status: 200,
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body: vec![body.to_string().into_bytes()],
        }
    }
}

#[cfg(feature = "fetch")]
fn read_request(stream: &TcpStream) -> Option<Seen> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let mut seen = Seen {
        method: parts.next()?.to_owned(),
        path: parts.next()?.to_owned(),
        ..Seen::default()
    };
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        seen.headers
            .insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
    }
    if let Some(length) = seen.headers.get("content-length") {
        seen.body = vec![0u8; length.parse().ok()?];
        reader.read_exact(&mut seen.body).ok()?;
    } else if seen.headers.get("transfer-encoding").map(String::as_str) == Some("chunked") {
        loop {
            let mut size = String::new();
            reader.read_line(&mut size).ok()?;
            let size = usize::from_str_radix(size.trim(), 16).ok()?;
            let mut chunk = vec![0u8; size + 2];
            reader.read_exact(&mut chunk).ok()?;
            if size == 0 {
                break;
            }
            seen.body.extend_from_slice(&chunk[..size]);
        }
    }
    Some(seen)
}

#[cfg(feature = "fetch")]
fn write_reply(mut stream: &TcpStream, reply: &Reply) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {} Status\r\nconnection: close\r\n", reply.status);
    for (name, value) in &reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if let [whole] = reply.body.as_slice() {
        head.push_str(&format!("content-length: {}\r\n\r\n", whole.len()));
        stream.write_all(head.as_bytes())?;
        stream.write_all(whole)?;
    } else {
        head.push_str("transfer-encoding: chunked\r\n\r\n");
        stream.write_all(head.as_bytes())?;
        for chunk in &reply.body {
            stream.write_all(format!("{:x}\r\n", chunk.len()).as_bytes())?;
            stream.write_all(chunk)?;
            stream.write_all(b"\r\n")?;
            stream.flush()?;
        }
        stream.write_all(b"0\r\n\r\n")?;
    }
    stream.flush()
}

/// Serves every connection with the handler, which writes its own bytes, and keeps what each request was.
#[cfg(feature = "fetch")]
fn serve_with(
    handler: impl Fn(&Seen, &mut TcpStream) -> std::io::Result<()> + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let (handler, seen) = (Arc::new(handler), log.clone());
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (handler, seen) = (handler.clone(), seen.clone());
            thread::spawn(move || {
                if let Some(request) = read_request(&stream) {
                    seen.lock().unwrap().push(request.clone());
                    let mut stream = stream;
                    // A client that hung up doesn't want the reply.
                    let _ = handler(&request, &mut stream);
                }
            });
        }
    });
    (base, log)
}

/// Serves every connection with the handler's whole reply, and keeps what each request was.
#[cfg(feature = "fetch")]
fn serve(
    handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let handler = Arc::new(handler);
    serve_with(move |seen, stream| write_reply(stream, &handler(seen)))
}

// ---- what a run gets ---------------------------------------------------------------------------------------------

#[test]
fn the_runtime_extension_installs_the_library() {
    let bench = bench(&[]);
    let mut checks = Vec::new();
    checks.extend([
        "typeof AbortController",
        "typeof ReadableStream",
        "typeof TextEncoderStream",
        "typeof Blob",
        "typeof File",
        "typeof FormData",
        "typeof env.get",
        "typeof fs.read",
        "typeof process.exec",
        "typeof time.sleep",
    ]);
    #[cfg(feature = "fetch")]
    checks.extend(["typeof fetch", "typeof Request", "typeof Response"]);
    #[cfg(feature = "crypto")]
    checks.push("typeof crypto.subtle.digest");
    #[cfg(feature = "compression")]
    checks.extend(["typeof CompressionStream", "typeof zip.create"]);
    let code = format!("return [{}]", checks.join(", "));
    let kinds = bench.run(&code).unwrap();
    let expected = vec![
        "function";
        10 + usize::from(cfg!(feature = "fetch")) * 3
            + usize::from(cfg!(feature = "crypto"))
            + usize::from(cfg!(feature = "compression")) * 2
    ];
    assert_eq!(kinds, json!(expected));
}

#[test]
fn the_boot_statement_still_installs_the_library() {
    let bench = bench(&[("REGION", "us-east-1")]);
    // The older shape: the host hands each run the library's globals itself, and the program starts with the boot
    // statement. It installs the same library, from the same cached image, over the same host functions.
    let std = bench.std.clone();
    let runtime = Runtime::make()
        .clock(std.clock_provider())
        .globals(move |_| std.globals())
        .limits(Limits {
            timeout_ms: Some(30_000),
            ..Limits::default()
        });
    let extended = bench
        .run("return [typeof fs.read, env.get('REGION'), time.now(), new Blob(['a']).size]")
        .unwrap();
    let booted = runtime
        .execute(
            format!(
                "{}\nreturn [typeof fs.read, env.get('REGION'), time.now(), new Blob(['a']).size]",
                Std::BOOT
            )
            .as_str(),
        )
        .result
        .map(|data| data.to_json())
        .unwrap_or_else(|error| panic!("{}", error.message_lossy()));
    assert_eq!(booted, extended);
    assert_eq!(booted, json!(["function", "us-east-1", START, 1]));
}

#[test]
fn an_embedder_picks_the_parts() {
    let whole = bench(&[]);
    #[cfg(feature = "crypto")]
    let parts = vec![Part::Time, Part::Crypto];
    #[cfg(not(feature = "crypto"))]
    let parts = vec![Part::Time];
    let std = Std::with_parts(
        Host {
            env: Arc::new(BTreeMap::new()),
            clock: Clock::manual(START),
            secrets: whole.secrets.clone(),
            cwd: whole.dir.clone(),
            user_agent: String::new(),
            ..Host::default()
        },
        &parts,
    )
    .unwrap();
    let runtime = runtime_of(&std);
    let outcome = runtime.execute(
        "return [typeof time, typeof crypto.subtle, typeof fetch, typeof fs, typeof process, typeof env, typeof AbortController]",
    );
    assert_eq!(
        json_of(&outcome),
        json!([
            "object",
            if cfg!(feature = "crypto") {
                "object"
            } else {
                "undefined"
            },
            "undefined",
            "undefined",
            "undefined",
            "undefined",
            "function"
        ])
    );
}

// ---- time and env ------------------------------------------------------------------------------------------------

#[test]
fn a_sleep_moves_the_manual_clock_and_nothing_waits() {
    let bench = bench(&[]);
    let times = bench
        .run("const before = time.now(); await time.sleep(90_000); return [before, time.now()]")
        .unwrap();
    assert_eq!(times, json!([START, START + 90_000]));
}

#[test]
fn env_get_reads_a_variable_as_text_or_as_a_handle() {
    let bench = bench(&[("REGION", "us-east-1"), ("TOKEN", "tok-4f9a")]);
    let got = bench
        .run("return [env.get('REGION'), env.get('MISSING') === undefined, env.get('TOKEN', { secret: true })]")
        .unwrap();
    assert_eq!(got[0], "us-east-1");
    assert_eq!(got[1], true);
    let handle = got[2].as_str().unwrap();
    assert!(!handle.contains("tok-4f9a"));
    assert_eq!(bench.reveal(handle), "tok-4f9a");
}

// ---- crypto ------------------------------------------------------------------------------------------------------

#[cfg(feature = "crypto")]
const HEX: &str = "const hex = (buffer) => [...new Uint8Array(buffer)].map((byte) => byte.toString(16).padStart(2, '0')).join('')\n";

#[cfg(feature = "crypto")]
#[test]
fn digest_and_hmac_match_their_published_vectors() {
    let bench = bench(&[]);
    let got = bench
        .run(&format!(
            "{HEX}const text = (s) => new TextEncoder().encode(s)
            const key = await crypto.subtle.importKey('raw', text('Jefe'), {{ name: 'HMAC', hash: 'SHA-256' }}, false, ['sign', 'verify'])
            const mac = await crypto.subtle.sign('HMAC', key, text('what do ya want for nothing?'))
            return [
              hex(await crypto.subtle.digest('SHA-256', text('abc'))),
              hex(await crypto.subtle.digest({{ name: 'SHA-1' }}, text('abc'))),
              hex(mac),
              await crypto.subtle.verify('HMAC', key, mac, text('what do ya want for nothing?')),
              await crypto.subtle.verify('HMAC', key, mac, text('something else')),
              key.type, key.extractable,
            ]"
        ))
        .unwrap();
    assert_eq!(
        got,
        json!([
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "a9993e364706816aba3e25717850c26c9cd0d89d",
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            true,
            false,
            "secret",
            false
        ])
    );
}

#[cfg(feature = "crypto")]
#[test]
fn a_key_made_from_a_handle_signs_without_its_bytes_entering_the_vm() {
    let bench = bench(&[("KEY", "Jefe")]);
    let got = bench
        .run(&format!(
            "{HEX}const secret = env.get('KEY', {{ secret: true }})
            const key = await crypto.subtle.importKey('raw', secret, {{ name: 'HMAC', hash: 'SHA-256' }}, false, ['sign'])
            const data = new TextEncoder().encode('what do ya want for nothing?')
            // An HMAC with a key made from a secret is a handle, unless the program says it may see it.
            const sealed = await crypto.subtle.sign('HMAC', key, data)
            const mac = await crypto.subtle.sign({{ name: 'HMAC', seal: false }}, key, data)
            return [hex(mac), secret, sealed]"
        ))
        .unwrap();
    assert_eq!(
        got[0],
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    assert!(!got[1].as_str().unwrap().contains("Jefe"));
    let sealed = got[2].as_str().unwrap();
    let mac: String = bench
        .secrets
        .reveal(sealed.as_bytes())
        .unwrap()
        .bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(mac, got[0].as_str().unwrap());
}

#[cfg(feature = "crypto")]
#[test]
fn a_chain_of_hmacs_keeps_its_intermediate_keys_in_the_host() {
    // The shape of a signing-key derivation: each signature is the key of the next, and only the last one shows.
    let bench = bench(&[("KEY", "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY")]);
    let got = bench
        .run(&format!(
            "{HEX}const text = (s) => new TextEncoder().encode(s)
            const hmac = {{ name: 'HMAC', hash: 'SHA-256' }}
            let key = await crypto.subtle.importKey('raw', 'AWS4' + env.get('KEY', {{ secret: true }}), hmac, false, ['sign'])
            const steps = []
            for (const part of ['20150830', 'us-east-1', 'iam', 'aws4_request']) {{
              const next = await crypto.subtle.sign({{ name: 'HMAC', seal: true }}, key, text(part))
              steps.push(next)
              key = await crypto.subtle.importKey('raw', next, hmac, false, ['sign'])
            }}
            return [hex(await crypto.subtle.sign({{ name: 'HMAC', seal: false }}, key, text('string to sign'))), steps]"
        ))
        .unwrap();
    // The same chain with the keys in hand.
    let mut key = b"AWS4wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_vec();
    for part in ["20150830", "us-east-1", "iam", "aws4_request"] {
        let signing = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key);
        key = ring::hmac::sign(&signing, part.as_bytes())
            .as_ref()
            .to_vec();
    }
    // The published signing key for these inputs (the SigV4 test suite's example).
    let derived: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        derived,
        "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9"
    );
    let signing = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key);
    let expected: String = ring::hmac::sign(&signing, b"string to sign")
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(got[0], expected);
    for step in got[1].as_array().unwrap() {
        assert!(step.is_string(), "a sealed signature is a handle: {step}");
    }
}

#[cfg(feature = "crypto")]
fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(feature = "crypto")]
#[test]
fn what_is_made_from_a_secret_comes_back_sealed_unless_the_program_says() {
    let bench = bench(&[("PIN", "1234")]);
    let got = bench
        .run(&format!(
            "{HEX}const text = (s) => new TextEncoder().encode(s)
            const pin = env.get('PIN', {{ secret: true }})
            const hmac = {{ name: 'HMAC', hash: 'SHA-256' }}
            const plainKey = await crypto.subtle.importKey('raw', text('public'), hmac, false, ['sign'])
            const secretKey = await crypto.subtle.importKey('raw', pin, hmac, false, ['sign'])
            return {{
              // Made from the secret: handles.
              digest: await crypto.subtle.digest('SHA-256', pin),
              again: await crypto.subtle.digest('SHA-256', pin),
              around: await crypto.subtle.digest('SHA-256', 'pin=' + pin),
              macOfSecret: await crypto.subtle.sign('HMAC', plainKey, pin),
              macWithSecret: await crypto.subtle.sign('HMAC', secretKey, text('data')),
              // Made from nothing secret: bytes, as the web has them.
              plain: hex(await crypto.subtle.digest('SHA-256', text('1234'))),
              plainMac: hex(await crypto.subtle.sign('HMAC', plainKey, text('data'))),
              // What the program says: bytes, or a handle.
              declassified: hex(await crypto.subtle.digest({{ name: 'SHA-256', seal: false }}, pin)),
              kept: await crypto.subtle.digest({{ name: 'SHA-256', seal: true }}, text('1234')),
            }}"
        ))
        .unwrap();
    let digest_of_pin = hex_of(ring::digest::digest(&ring::digest::SHA256, b"1234").as_ref());
    let handle = |name: &str| {
        let value = got[name]
            .as_str()
            .unwrap_or_else(|| panic!("{name} is a handle: {got}"));
        assert!(value.starts_with("__secret_"), "{name}: {value}");
        bench
            .secrets
            .reveal(value.as_bytes())
            .unwrap()
            .bytes
            .to_vec()
    };
    assert_eq!(hex_of(&handle("digest")), digest_of_pin);
    assert_eq!(hex_of(&handle("again")), digest_of_pin);
    // Two digests of one secret are two handles: their text says nothing of whether they are equal.
    assert_ne!(got["digest"], got["again"]);
    assert_eq!(
        hex_of(&handle("around")),
        hex_of(ring::digest::digest(&ring::digest::SHA256, b"pin=1234").as_ref())
    );
    let mac = |key: &[u8], data: &[u8]| {
        hex_of(ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key), data).as_ref())
    };
    assert_eq!(hex_of(&handle("macOfSecret")), mac(b"public", b"1234"));
    assert_eq!(hex_of(&handle("macWithSecret")), mac(b"1234", b"data"));
    assert_eq!(got["plain"], digest_of_pin);
    assert_eq!(got["plainMac"], mac(b"public", b"data"));
    assert_eq!(got["declassified"], digest_of_pin);
    assert_eq!(hex_of(&handle("kept")), digest_of_pin);
}

#[cfg(feature = "crypto")]
#[test]
fn a_sigv4_signing_key_stays_in_the_host_and_the_signature_comes_out_when_asked() {
    // The example of AWS's "Create a signed AWS API request": its canonical request's hash, signing key and
    // signature.
    let bench = bench(&[("KEY", "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY")]);
    let got = bench
        .run(&format!(
            "{HEX}const text = (s) => new TextEncoder().encode(s)
            const hmac = {{ name: 'HMAC', hash: 'SHA-256' }}
            let key = await crypto.subtle.importKey('raw', 'AWS4' + env.get('KEY', {{ secret: true }}), hmac, false, ['sign'])
            const links = []
            for (const part of ['20150830', 'us-east-1', 'iam', 'aws4_request']) {{
              const next = await crypto.subtle.sign('HMAC', key, text(part))
              links.push(next)
              key = await crypto.subtle.importKey('raw', next, hmac, false, ['sign'])
            }}
            const canonical = ['GET', '/', 'Action=ListUsers&Version=2010-05-08',
              'content-type:application/x-www-form-urlencoded; charset=utf-8', 'host:iam.amazonaws.com',
              'x-amz-date:20150830T123600Z', '', 'content-type;host;x-amz-date',
              'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855'].join('\\n')
            const hashed = hex(await crypto.subtle.digest('SHA-256', text(canonical)))
            const toSign = ['AWS4-HMAC-SHA256', '20150830T123600Z', '20150830/us-east-1/iam/aws4_request', hashed].join('\\n')
            const signature = hex(await crypto.subtle.sign({{ name: 'HMAC', seal: false }}, key, text(toSign)))
            return {{ links, hashed, signature }}"
        ))
        .unwrap();
    assert_eq!(
        got["hashed"],
        "f536975d06c0309214f805bb90ccff089219ecd68b2577efef23edd43b7e1a59"
    );
    assert_eq!(
        got["signature"],
        "5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
    );
    // Every link of the chain stayed in the host without asking, the signing key last.
    let links = got["links"].as_array().unwrap();
    for link in links {
        assert!(link.as_str().unwrap().starts_with("__secret_"), "{link}");
    }
    let signing_key = bench
        .secrets
        .reveal(links[3].as_str().unwrap().as_bytes())
        .unwrap();
    assert_eq!(
        hex_of(&signing_key.bytes),
        "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9"
    );
}

#[cfg(all(feature = "crypto", feature = "fetch"))]
#[test]
fn a_body_is_hashed_as_fetch_sends_it() {
    let (base, log) = serve(|_| Reply::text(200, "ok"));
    // A secret with what JSON and forms escape in it.
    let bench = bench(&[("API_KEY", "p\"a\\ss w&rd=é/#?\n")]);
    let got = bench
        .run_with(
            &format!(
                "{HEX}const key = env.get('API_KEY', {{ secret: true }})
                const json = JSON.stringify({{ token: key, auth: 'Bearer ' + key, n: 1 }})
                const form = 'user=app&password=' + key
                await fetch(base + '/json', {{ method: 'POST', headers: {{ 'content-type': 'application/json' }}, body: json }})
                await fetch(base + '/form', {{ method: 'POST', headers: {{ 'content-type': 'application/x-www-form-urlencoded' }}, body: form }})
                const sha = async (contentType, data) => hex(await crypto.subtle.digest({{ name: 'SHA-256', contentType, seal: false }}, data))
                return [
                  await sha('application/json; charset=utf-8', json),
                  await sha('application/x-www-form-urlencoded', form),
                  await sha(undefined, json),
                ]"
            ),
            json!({ "base": base }),
        )
        .unwrap();
    let seen = log.lock().unwrap();
    let sha = |bytes: &[u8]| hex_of(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref());
    assert_eq!(got[0], sha(&seen[0].body));
    assert_eq!(got[1], sha(&seen[1].body));
    // Without a content type the handle is its bytes as they are: not what went out in the JSON body.
    assert_ne!(got[2], got[0]);
}

#[cfg(feature = "crypto")]
#[test]
fn a_seal_crypto_cannot_read_is_an_error_and_never_bytes() {
    let bench = bench(&[("PIN", "1234")]);
    let got = bench
        .run(
            "const pin = env.get('PIN', { secret: true })
            const key = await crypto.subtle.importKey('raw', pin, { name: 'HMAC', hash: 'SHA-256' }, false, ['sign'])
            const out = []
            const attempt = async (work) => {
              try {
                out.push(await work())
              } catch (error) {
                out.push([error.name, error.message])
              }
            }
            await attempt(() => crypto.subtle.digest({ name: 'SHA-256', seal: 'false' }, pin))
            await attempt(() => crypto.subtle.digest({ name: 'SHA-256', seal: 0 }, pin))
            await attempt(() => crypto.subtle.digest({ name: 'SHA-256', contentType: 7 }, pin))
            await attempt(() => crypto.subtle.sign({ name: 'HMAC', seal: 'no' }, key, 'data'))
            return out",
        )
        .unwrap();
    assert_eq!(
        got,
        json!([
            ["TypeError", "seal is true or false"],
            ["TypeError", "seal is true or false"],
            ["TypeError", "contentType is a string"],
            ["TypeError", "seal is true or false"],
        ])
    );
}

#[cfg(all(feature = "crypto", feature = "labels"))]
#[test]
fn a_labeled_seal_is_refused_and_never_declassifies() {
    use psychoscript::{Labels, Verdict};
    let bench = bench(&[("PIN", "1234")]);
    let runtime = bench.runtime().labels(|_| Ok(Verdict::Allow)).globals(|_| {
        [(
            "label",
            HostValue::from(HostFunction::new(|args, _| {
                args.first()
                    .cloned()
                    .unwrap_or_default()
                    .labeled(Labels::new(["test"]))
            })),
        )]
    });
    let outcome = runtime.execute(
        "const pin = env.get('PIN', { secret: true })
        const out = []
        for (const algorithm of [{ name: 'SHA-256', seal: label(false) }, label({ name: 'SHA-256', seal: false }), label('SHA-256')]) {
          try {
            out.push(await crypto.subtle.digest(algorithm, pin))
          } catch (error) {
            out.push(error.name)
          }
        }
        // A key that is no secret: what it signs is bytes unless the algorithm seals it, which a label can't hide.
        const plain = await crypto.subtle.importKey('raw', new TextEncoder().encode('plain-key'), { name: 'HMAC', hash: 'SHA-256' }, false, ['sign'])
        for (const algorithm of [label({ name: 'HMAC', seal: true }), { name: 'HMAC', seal: label(true) }, label('HMAC'), { name: label('HMAC') }]) {
          try {
            out.push(await crypto.subtle.sign(algorithm, plain, 'data'))
          } catch (error) {
            out.push(error.name)
          }
        }
        return out",
    );
    assert_eq!(
        json_of(&outcome),
        json!([
            "TypeError",
            "TypeError",
            "TypeError",
            "TypeError",
            "TypeError",
            "TypeError",
            "TypeError"
        ])
    );
}

#[cfg(feature = "crypto")]
#[test]
fn sign_takes_only_the_algorithm_its_key_was_made_for_and_a_seal_that_is_true_or_false() {
    let bench = bench(&[]);
    let pem = include_str!("fixtures/rsa-test-key.pem");
    std::fs::write(bench.dir.join("rsa.pem"), pem).unwrap();
    let got = bench
        .run(
            "const plain = await crypto.subtle.importKey('raw', new TextEncoder().encode('plain-key'), { name: 'HMAC', hash: 'SHA-256' }, false, ['sign'])
            const pss = await crypto.subtle.importKey('pkcs8', await fs.read('rsa.pem'), { name: 'RSA-PSS', hash: 'SHA-256' }, false, ['sign'])
            const attempt = async (run) => {
              try {
                const made = await run()
                return typeof made === 'string' ? 'handle' : 'bytes'
              } catch (error) {
                return error.name
              }
            }
            return {
              sealed: await attempt(() => crypto.subtle.sign({ name: 'HMAC', seal: true }, plain, 'data')),
              open: await attempt(() => crypto.subtle.sign('HMAC', plain, 'data')),
              sealNull: await attempt(() => crypto.subtle.sign({ name: 'HMAC', seal: null }, plain, 'data')),
              digestSealNull: await attempt(() => crypto.subtle.digest({ name: 'SHA-256', seal: null }, 'data')),
              otherName: await attempt(() => crypto.subtle.sign('RSA-PSS', plain, 'data')),
              noName: await attempt(() => crypto.subtle.sign({ seal: true }, plain, 'data')),
              nameNumber: await attempt(() => crypto.subtle.sign({ name: 1 }, plain, 'data')),
              algorithmNumber: await attempt(() => crypto.subtle.sign(1, plain, 'data')),
              rsaAsHmac: await attempt(() => crypto.subtle.sign('HMAC', pss, 'data')),
              saltText: await attempt(() => crypto.subtle.sign({ name: 'RSA-PSS', saltLength: '32' }, pss, 'data')),
              verifyOther: await attempt(() => crypto.subtle.verify('RSA-PSS', plain, new Uint8Array(32), 'data')),
            }",
        )
        .unwrap();
    assert_eq!(
        got,
        json!({
            "sealed": "handle",
            "open": "bytes",
            "sealNull": "TypeError",
            "digestSealNull": "TypeError",
            "otherName": "InvalidAccessError",
            "noName": "InvalidAccessError",
            "nameNumber": "TypeError",
            "algorithmNumber": "TypeError",
            "rsaAsHmac": "InvalidAccessError",
            "saltText": "TypeError",
            "verifyOther": "InvalidAccessError",
        })
    );
}
#[cfg(feature = "crypto")]
#[test]
fn rsa_and_ecdsa_keys_sign_what_their_public_halves_verify() {
    use ring::signature::{self, KeyPair};
    let bench = bench(&[]);
    let pem = include_str!("fixtures/rsa-test-key.pem");
    let rng = ring::rand::SystemRandom::new();
    let ecdsa =
        signature::EcdsaKeyPair::generate_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .unwrap();
    std::fs::write(bench.dir.join("ec.der"), ecdsa.as_ref()).unwrap();
    std::fs::write(bench.dir.join("rsa.pem"), pem).unwrap();
    let got = bench
        .run(
            "const data = new TextEncoder().encode('header.payload')
            const list = (buffer) => [...new Uint8Array(buffer)]
            // The PEM never enters the VM: it is read as a handle, and the key is made from the handle.
            const pem = await fs.read('rsa.pem', { secret: true })
            const rsa = await crypto.subtle.importKey('pkcs8', pem, { name: 'RSASSA-PKCS1-v1_5', hash: 'SHA-256' }, false, ['sign'])
            const pss = await crypto.subtle.importKey('pkcs8', pem, { name: 'RSA-PSS', hash: 'SHA-256' }, false, ['sign'])
            const ec = await crypto.subtle.importKey('pkcs8', await fs.read('ec.der'), { name: 'ECDSA', namedCurve: 'P-256' }, false, ['sign'])
            return [
              list(await crypto.subtle.sign('RSASSA-PKCS1-v1_5', rsa, data)),
              list(await crypto.subtle.sign({ name: 'RSA-PSS', saltLength: 32 }, pss, data)),
              list(await crypto.subtle.sign({ name: 'ECDSA', hash: 'SHA-256' }, ec, data)),
              rsa.type,
            ]",
        )
        .unwrap();
    let bytes = |value: &Value| -> Vec<u8> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|byte| byte.as_u64().unwrap() as u8)
            .collect()
    };
    let der = pem_der(pem);
    let rsa = ring::rsa::KeyPair::from_pkcs8(&der).unwrap();
    signature::UnparsedPublicKey::new(
        &signature::RSA_PKCS1_2048_8192_SHA256,
        rsa.public().as_ref(),
    )
    .verify(b"header.payload", &bytes(&got[0]))
    .unwrap();
    signature::UnparsedPublicKey::new(&signature::RSA_PSS_2048_8192_SHA256, rsa.public().as_ref())
        .verify(b"header.payload", &bytes(&got[1]))
        .unwrap();
    let pair = signature::EcdsaKeyPair::from_pkcs8(
        &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        ecdsa.as_ref(),
        &rng,
    )
    .unwrap();
    signature::UnparsedPublicKey::new(
        &signature::ECDSA_P256_SHA256_FIXED,
        pair.public_key().as_ref(),
    )
    .verify(b"header.payload", &bytes(&got[2]))
    .unwrap();
    assert_eq!(got[3], "private");
}

/// The DER inside a PEM file's first block.
#[cfg(feature = "crypto")]
fn pem_der(pem: &str) -> Vec<u8> {
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let (mut bits, mut count) = (0u32, 0);
    for byte in body.bytes().filter(|byte| *byte != b'=') {
        let value = alphabet.iter().position(|other| *other == byte).unwrap() as u32;
        bits = (bits << 6) | value;
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    out
}

#[cfg(feature = "crypto")]
#[test]
fn what_crypto_does_not_do_is_an_error_with_a_name() {
    let bench = bench(&[]);
    let names = bench
        .run(
            "const names = []
            const attempt = async (work) => { try { await work() } catch (error) { names.push(error.name) } }
            const raw = new Uint8Array(32)
            await attempt(() => crypto.subtle.digest('MD5', raw))
            await attempt(() => crypto.subtle.importKey('raw', raw, { name: 'HMAC', hash: 'SHA-256' }, true, ['sign']))
            await attempt(() => crypto.subtle.importKey('jwk', raw, { name: 'HMAC', hash: 'SHA-256' }, false, ['sign']))
            await attempt(() => crypto.subtle.importKey('pkcs8', raw, { name: 'ECDSA', namedCurve: 'P-256' }, false, ['sign']))
            await attempt(() => crypto.subtle.sign('HMAC', {}, raw))
            return names",
        )
        .unwrap();
    assert_eq!(
        names,
        json!([
            "NotSupportedError",
            "NotSupportedError",
            "NotSupportedError",
            "DataError",
            "TypeError"
        ])
    );
}

#[cfg(feature = "crypto")]
#[test]
fn random_values_fill_an_array_and_a_random_secret_is_a_handle() {
    let bench = bench(&[]);
    let got = bench
        .run(
            "const bytes = crypto.getRandomValues(new Uint8Array(32))
            const words = crypto.getRandomValues(new Uint32Array(4))
            const secret = crypto.randomSecret(40, 'abc123')
            await fs.write('secret.txt', 'pw=' + secret)
            return [bytes.some((byte) => byte !== 0), words.length, crypto.randomUUID(), secret, bytes.length]",
        )
        .unwrap();
    assert_eq!(got[0], true);
    assert_eq!(got[1], 4);
    let uuid = got[2].as_str().unwrap();
    assert_eq!(uuid.len(), 36);
    assert_eq!(&uuid[14..15], "4");
    let written = std::fs::read_to_string(bench.dir.join("secret.txt")).unwrap();
    let password = written.strip_prefix("pw=").unwrap();
    assert_eq!(password.len(), 40);
    assert!(password.chars().all(|c| "abc123".contains(c)));
    assert!(!got[3].as_str().unwrap().contains(password));
}

#[cfg(feature = "crypto")]
#[test]
fn a_secret_is_sealed_to_a_public_key_and_only_the_box_comes_back() {
    use ring::agreement::{EphemeralPrivateKey, X25519};
    let rng = ring::rand::SystemRandom::new();
    let recipient = EphemeralPrivateKey::generate(&X25519, &rng).unwrap();
    let public: Vec<u8> = recipient.compute_public_key().unwrap().as_ref().to_vec();
    let bench = bench(&[("TOKEN", "hunter2")]);
    let handle = bench.secrets.seal(zeroize::Zeroizing::new(b"x".to_vec()));
    // A handle of the same shape with a number nothing was sealed under.
    let forged = handle.replace("_0__", "_41__");
    let got = bench
        .run_with(
            "const token = env.get('TOKEN', { secret: true })
            const key = new Uint8Array(publicKey)
            const box = await crypto.sealedBox(key, token)
            const again = await crypto.sealedBox(key.buffer, token)
            const errors = []
            const attempt = async (work) => {
              try {
                errors.push(await work())
              } catch (error) {
                errors.push([error.name, error.message])
              }
            }
            await attempt(() => crypto.sealedBox(btoa(String.fromCharCode(...key)), token))
            await attempt(() => crypto.sealedBox(key.slice(1), token))
            await attempt(() => crypto.sealedBox(new Uint8Array(32), token))
            await attempt(() => crypto.sealedBox(key, 42))
            await attempt(() => crypto.sealedBox(key, forged))
            return { box: [...box], again: [...again], token, errors }",
            json!({ "publicKey": public, "forged": forged }),
        )
        .unwrap();
    let made: Vec<u8> = got["box"]
        .as_array()
        .unwrap()
        .iter()
        .map(|byte| byte.as_u64().unwrap() as u8)
        .collect();
    // The secret's 7 bytes went in, not the handle's text: the box is the sender's key, the tag and 7 bytes.
    assert_eq!(made.len(), 32 + 16 + "hunter2".len());
    assert!(!made.windows(7).any(|window| window == b"hunter2"));
    assert_ne!(
        got["box"], got["again"],
        "each box has a key pair of its own"
    );
    assert!(!got.to_string().contains("hunter2"), "{got}");
    assert_eq!(
        got["errors"],
        json!([
            [
                "TypeError",
                "The public key is an ArrayBuffer or a view of one."
            ],
            [
                "DataError",
                "a sealed box's public key is the 32 bytes of an X25519 key"
            ],
            [
                "DataError",
                "the public key is a point of small order, which would let anyone open the box"
            ],
            [
                "TypeError",
                "The message is an ArrayBuffer, a view of one, or a string that holds a secret handle."
            ],
            ["TypeError", "the secret handle 41 has no value in this run"],
        ])
    );
}

#[cfg(feature = "crypto")]
#[test]
fn a_sealed_box_checks_its_key_first_and_holds_at_most_a_mebibyte() {
    use ring::agreement::{EphemeralPrivateKey, X25519};
    let rng = ring::rand::SystemRandom::new();
    let recipient = EphemeralPrivateKey::generate(&X25519, &rng).unwrap();
    let public: Vec<u8> = recipient.compute_public_key().unwrap().as_ref().to_vec();
    let big = "k".repeat(4096);
    let bench = bench(&[("BIG", big.as_str())]);
    let handle = bench.secrets.seal(zeroize::Zeroizing::new(b"x".to_vec()));
    let forged = handle.replace("_0__", "_41__");
    let got = bench
        .run_with(
            "const key = new Uint8Array(publicKey)
            const big = env.get('BIG', { secret: true })
            const out = []
            const attempt = async (work) => {
              try {
                const made = await work()
                out.push(made.length)
              } catch (error) {
                out.push([error.name, error.message])
              }
            }
            // A key that can't seal is the error, before the message's handles are looked at.
            await attempt(() => crypto.sealedBox(key.slice(1), forged))
            await attempt(() => crypto.sealedBox(new Uint8Array(33), forged))
            // Too long as the program gave it, and too long once its handles are their bytes.
            await attempt(() => crypto.sealedBox(key, 'x'.repeat(1024 * 1024 + 1)))
            await attempt(() => crypto.sealedBox(key, new Uint8Array(1024 * 1024 + 1)))
            await attempt(() => crypto.sealedBox(key, big.repeat(257)))
            await attempt(() => crypto.sealedBox(key, big.repeat(256)))
            return out",
            json!({ "publicKey": public, "forged": forged }),
        )
        .unwrap();
    let key_error = json!([
        "DataError",
        "a sealed box's public key is the 32 bytes of an X25519 key"
    ]);
    let quota = json!(["QuotaExceededError", "a sealed box holds at most 1 MiB"]);
    assert_eq!(
        got,
        json!([key_error, key_error, quota, quota, quota, 1024 * 1024 + 48])
    );
}

// ---- fs and process ----------------------------------------------------------------------------------------------

#[test]
fn fs_reads_writes_lists_stats_and_removes() {
    let bench = bench(&[]);
    let got = bench
        .run(
            "await fs.write('out/a.txt', 'hello')
            await fs.write('out/b.bin', new Uint8Array([1, 2, 3]), { mode: 0o600 })
            const stat = await fs.stat('out/b.bin')
            const listed = await fs.list('out')
            const missing = await fs.stat('out/none')
            const removed = [await fs.remove('out/a.txt'), await fs.remove('out/a.txt')]
            let code
            try { await fs.read('out/a.txt') } catch (error) { code = error.code }
            return {
              text: await fs.read('out/b.bin').then((bytes) => [...bytes]),
              utf8: await fs.write('c.txt', 'héllo').then(() => fs.read('c.txt', 'utf8')),
              stat: [stat.type, stat.size, stat.mode], listed, missing, removed, code,
              gone: await fs.remove('out', { recursive: true }).then(() => fs.stat('out')),
            }",
        )
        .unwrap();
    assert_eq!(
        got,
        json!({
            "text": [1, 2, 3],
            "utf8": "héllo",
            "stat": ["file", 3, 0o600],
            "listed": [{ "name": "a.txt", "type": "file" }, { "name": "b.bin", "type": "file" }],
            "missing": null,
            "removed": [true, false],
            "code": "ENOENT",
            "gone": null,
        })
    );
}

#[test]
fn exec_runs_a_command_with_exactly_the_environment_it_is_given() {
    let bench = bench(&[("PATH", "/usr/bin:/bin"), ("LEAK", "from-the-machine")]);
    let got = bench
        .run(
            "const path = env.get('PATH')
            const ran = await process.exec(['sh', '-c', 'echo out:$GREETING:$LEAK; echo err >&2; cat; exit 3'], { env: { PATH: path, GREETING: 'hi' }, stdin: 'from stdin' })
            let code
            try { await process.exec(['no-such-program-anywhere']) } catch (error) { code = error.code }
            let late
            try { await process.exec(['sh', '-c', 'exec sleep 30'], { env: { PATH: path }, timeoutMs: 20 }) } catch (error) { late = error.name }
            return [ran, code, late]",
        )
        .unwrap();
    assert_eq!(
        got[0],
        json!({ "code": 3, "signal": null, "stdout": "out:hi:\nfrom stdin", "stderr": "err\n", "truncated": false })
    );
    assert_eq!(got[1], "ENOENT");
    assert_eq!(got[2], "TimeoutError");
}

#[test]
fn a_secret_given_to_a_command_reaches_it_and_does_not_come_back() {
    let bench = bench(&[("PATH", "/usr/bin:/bin"), ("DB_PASSWORD", "s3cr3t-pa55")]);
    let got = bench
        .run(
            "const password = env.get('DB_PASSWORD', { secret: true })
            const ran = await process.exec(['sh', '-c', 'printf %s \"$URL\" > seen.txt; echo \"connecting to $URL\"'], {
              env: { PATH: env.get('PATH'), URL: 'postgres://app:' + password + '@db/app' },
            })
            return ran.stdout",
        )
        .unwrap();
    assert_eq!(got, "connecting to postgres://app:[secret]@db/app\n");
    assert_eq!(
        std::fs::read_to_string(bench.dir.join("seen.txt")).unwrap(),
        "postgres://app:s3cr3t-pa55@db/app"
    );
}

#[test]
fn exec_seals_the_paths_of_what_a_command_prints_and_what_a_pattern_finds() {
    let bench = bench(&[("PATH", "/usr/bin:/bin"), ("GIVEN", "s3cr3t-given")]);
    // A credential_process: its keys as JSON on stdout, a note on stderr. The session token is one the command was
    // given, as a process that refreshes a token prints it back.
    std::fs::write(
        bench.dir.join("credentials.sh"),
        "printf '{\"Version\":1,\"AccessKeyId\":\"AKIDPROCESS\",\"SecretAccessKey\":\"wJalr/process+key\",\"SessionToken\":\"%s\",\"Expiration\":\"2026-12-11T16:00:00Z\",\"Echo\":\"%s\"}' \"$TOKEN\" \"$TOKEN\"\necho 'refreshed' >&2\n",
    )
    .unwrap();
    let got = bench
        .run(
            "const vars = { PATH: env.get('PATH'), TOKEN: env.get('GIVEN', { secret: true }) }
            const json = await process.exec(['sh', 'credentials.sh'], { env: vars, seal: ['$.SecretAccessKey', '$.SessionToken'] })
            const keys = JSON.parse(json.stdout)
            const text = await process.exec(['sh', '-c', 'echo export AWS_ACCESS_KEY_ID=AKIDENV; echo export AWS_SECRET_ACCESS_KEY=env/secret+key'], {
              env: vars,
              seal: /^export AWS_SECRET_ACCESS_KEY=(.+)$/m,
            })
            return { json: { ...json, stdout: undefined }, keys, text }",
        )
        .unwrap();
    let shown = got.to_string();
    for secret in ["wJalr/process+key", "s3cr3t-given", "env/secret+key"] {
        assert!(
            !shown.contains(secret),
            "{secret} reached the program: {shown}"
        );
    }
    assert_eq!(got["json"]["code"], 0);
    assert_eq!(got["json"]["stderr"], "refreshed\n");
    assert_eq!(got["keys"]["AccessKeyId"], "AKIDPROCESS");
    assert_eq!(got["keys"]["Expiration"], "2026-12-11T16:00:00Z");
    assert_eq!(
        bench.reveal(got["keys"]["SecretAccessKey"].as_str().unwrap()),
        "wJalr/process+key"
    );
    // Sealed as the command printed it: the token it was given, not "[secret]".
    assert_eq!(
        bench.reveal(got["keys"]["SessionToken"].as_str().unwrap()),
        "s3cr3t-given"
    );
    // Where the seal names nothing, what went in is taken out as before.
    assert_eq!(got["keys"]["Echo"], "[secret]");
    let text = got["text"]["stdout"].as_str().unwrap();
    let handle = text
        .strip_prefix("export AWS_ACCESS_KEY_ID=AKIDENV\nexport AWS_SECRET_ACCESS_KEY=")
        .and_then(|rest| rest.strip_suffix('\n'))
        .unwrap();
    assert_eq!(bench.reveal(handle), "env/secret+key");
}

#[test]
fn output_exec_cannot_seal_is_an_error_and_never_comes_back() {
    let bench = bench(&[("PATH", "/usr/bin:/bin")]);
    let got = bench
        .run(
            "const vars = { PATH: env.get('PATH') }
            const attempt = async (command, options) => {
              try {
                return { ran: await process.exec(command, { env: vars, ...options }) }
              } catch (error) {
                return [error.name, error.message]
              }
            }
            return {
              notJson: await attempt(['sh', '-c', 'echo SecretAccessKey=sk_live_text; exit 2'], { seal: ['$.SecretAccessKey'] }),
              notText: await attempt(['sh', '-c', 'printf \"key=\\\\377sk_live_binary\"'], { seal: /key=(.*)/ }),
              cut: await attempt(['sh', '-c', 'printf \"{\\\\\"k\\\\\":\\\\\"sk_live_cut\"; head -c 5000000 /dev/zero | tr \"\\\\0\" a'], { seal: ['$.k'] }),
              onePath: await attempt(['sh', '-c', 'echo ran > ran.txt'], { seal: '$.k' }),
              // A command that fails without printing shows why.
              failed: await attempt(['sh', '-c', 'echo denied >&2; exit 3'], { seal: ['$.k'] }),
            }",
        )
        .unwrap();
    assert!(
        !got.to_string().contains("sk_live"),
        "a secret reached the program: {got}"
    );
    assert_eq!(
        got["notJson"],
        json!([
            "Error",
            "what sh printed is not JSON, so its paths can't be sealed (it ended with exit code 2)"
        ])
    );
    assert_eq!(
        got["notText"],
        json!([
            "Error",
            "what sh printed is not UTF-8 text, so a pattern can't seal it (it ended with exit code 0)"
        ])
    );
    assert_eq!(
        got["cut"],
        json!([
            "Error",
            "sh printed more than 4 MiB, so what it printed can't be sealed (it ended with exit code 0)"
        ])
    );
    // A seal it can't read stops the command before it runs.
    assert_eq!(got["onePath"][0], "TypeError");
    assert!(!bench.dir.join("ran.txt").exists());
    assert_eq!(
        got["failed"]["ran"],
        json!({ "code": 3, "signal": null, "stdout": "", "stderr": "denied\n", "truncated": false })
    );
}

#[cfg(feature = "labels")]
#[test]
fn a_labeled_option_of_exec_is_refused_and_the_command_does_not_run() {
    let bench = bench(&[("PATH", "/usr/bin:/bin")]);
    let outcome = labeled_runtime(&bench).execute(
        "const vars = { PATH: env.get('PATH') }
        const command = ['sh', '-c', 'echo ran >> ran.txt; echo {}']
        const out = []
        for (const options of [label({ env: vars, seal: ['$.k'] }), { env: vars, seal: label(['$.k']) }]) {
          try {
            out.push(await process.exec(command, options))
          } catch (error) {
            out.push(error.message)
          }
        }
        return out",
    );
    assert_eq!(
        json_of(&outcome),
        json!([
            "the options of process.exec are a labeled value, which it can't read",
            "seal is a list of JSON paths, such as [\"$.token\"], or a RegExp",
        ])
    );
    assert!(!bench.dir.join("ran.txt").exists());
}

#[cfg(feature = "labels")]
#[test]
fn a_labeled_env_cwd_stdin_or_timeout_of_exec_is_refused_and_the_command_does_not_run() {
    let bench = bench(&[("PATH", "/usr/bin:/bin")]);
    std::fs::create_dir(bench.dir.join("sub")).unwrap();
    let outcome = labeled_runtime(&bench).execute(
        "const vars = { PATH: env.get('PATH') }
        const command = ['/bin/sh', '-c', 'echo ran >> ran.txt']
        const out = []
        for (const options of [{ env: label(vars) }, { env: vars, cwd: label('sub') }, { env: vars, stdin: label('in') }, { env: vars, timeoutMs: label(1) }]) {
          try {
            out.push(await process.exec(command, options))
          } catch (error) {
            out.push([error.name, error.message])
          }
        }
        return out",
    );
    assert_eq!(
        json_of(&outcome),
        json!([
            [
                "TypeError",
                "process.exec's env is an object of names and string values"
            ],
            ["TypeError", "process.exec's cwd is a string"],
            [
                "TypeError",
                "process.exec's stdin is a string, an ArrayBuffer or a view of one"
            ],
            [
                "TypeError",
                "process.exec's timeoutMs is a finite number of milliseconds"
            ],
        ])
    );
    assert!(!bench.dir.join("ran.txt").exists());
    assert!(!bench.dir.join("sub").join("ran.txt").exists());
}

#[test]
fn exec_options_it_cannot_read_stop_the_command_before_it_runs() {
    let bench = bench(&[("PATH", "/usr/bin:/bin")]);
    let got = bench
        .run(
            "const command = ['/bin/sh', '-c', 'echo k=sk_live_options; echo ran >> ran.txt']
            const attempts = {
              paths: ['$.k'],
              pattern: /k=(.+)/,
              text: 'utf8',
              yes: true,
              cwdNumber: { cwd: 123 },
              timeoutText: { timeoutMs: '1' },
              timeoutNaN: { timeoutMs: NaN },
              envText: { env: 'PATH=/bin' },
              stdinNumber: { stdin: 5 },
              inheritedSeal: Object.create({ seal: /k=(.+)/ }),
              hiddenSeal: Object.defineProperty({}, 'seal', { value: /k=(.+)/ }),
            }
            const out = {}
            for (const [name, options] of Object.entries(attempts)) {
              try {
                out[name] = { ran: await process.exec(command, options) }
              } catch (error) {
                out[name] = [error.name, error.message]
              }
            }
            // null is no options, as undefined is.
            out.none = (await process.exec(['/bin/sh', '-c', 'echo none'], null)).stdout
            return out",
        )
        .unwrap();
    assert!(
        !got.to_string().contains("sk_live_options"),
        "a command ran unsealed: {got}"
    );
    for name in [
        "paths",
        "pattern",
        "text",
        "yes",
        "cwdNumber",
        "timeoutText",
        "timeoutNaN",
        "envText",
        "stdinNumber",
        "inheritedSeal",
        "hiddenSeal",
    ] {
        assert_eq!(got[name][0], "TypeError", "{name}: {}", got[name]);
    }
    assert!(!bench.dir.join("ran.txt").exists());
    assert_eq!(got["none"], "none\n");
}

#[test]
fn what_went_in_is_taken_out_of_the_output_and_never_out_of_a_handle() {
    // Secrets that are part of every handle MemorySecrets makes: "secret", "__", and digits of the handles' numbers.
    for given in ["secret", "1", "__", "_"] {
        let bench = bench(&[("PATH", "/usr/bin:/bin"), ("GIVEN", given)]);
        std::fs::write(
            bench.dir.join("keys.sh"),
            "printf '{\"SecretAccessKey\":\"wJalr/process+key\",\"Echo\":\"%s\"}' \"$IN\"\necho\necho \"key=other/key $IN\" >&2\n",
        )
        .unwrap();
        let got = bench
            .run(
                "const vars = { PATH: env.get('PATH'), IN: env.get('GIVEN', { secret: true }) }
                // Some handles first, so the ones the seal makes have more than one digit.
                for (let i = 0; i < 12; i++) env.get('GIVEN', { secret: true })
                const json = await process.exec(['sh', 'keys.sh'], { env: vars, seal: ['$.SecretAccessKey'] })
                const text = await process.exec(['sh', '-c', 'echo \"key=$KEY\"'], { env: { ...vars, KEY: 'wJalr/text+key' }, seal: /key=(.+)/ })
                return { keys: JSON.parse(json.stdout), text: text.stdout }",
            )
            .unwrap();
        assert_eq!(
            bench.reveal(got["keys"]["SecretAccessKey"].as_str().unwrap()),
            "wJalr/process+key",
            "{given}: {got}"
        );
        assert_eq!(got["keys"]["Echo"], "[secret]", "{given}: {got}");
        let handle = got["text"]
            .as_str()
            .unwrap()
            .strip_prefix("key=")
            .and_then(|rest| rest.strip_suffix('\n'))
            .unwrap();
        assert_eq!(bench.reveal(handle), "wJalr/text+key", "{given}: {got}");
    }
}

#[test]
fn a_secret_that_json_escapes_is_taken_out_of_a_sealed_document() {
    let bench = bench(&[("PATH", "/usr/bin:/bin"), ("GIVEN", "sk_live_\"q\\b\n")]);
    // The command prints the secret it was given in a field the seal doesn't name, as JSON writes it.
    std::fs::write(
        bench.dir.join("keys.sh"),
        r#"printf '%s' '{"k":"sk_live_sealed","echo":"sk_live_\"q\\b\n"}'"#,
    )
    .unwrap();
    let got = bench
        .run(
            "const vars = { PATH: env.get('PATH'), IN: env.get('GIVEN', { secret: true }) }
            const sealed = await process.exec(['sh', 'keys.sh'], { env: vars, seal: ['$.k'] })
            const plain = await process.exec(['sh', 'keys.sh'], { env: vars })
            return { sealed: JSON.parse(sealed.stdout), plain: plain.stdout }",
        )
        .unwrap();
    assert!(
        !got.to_string().contains("sk_live_\\\"q"),
        "the secret reached the program: {got}"
    );
    assert_eq!(got["sealed"]["echo"], "[secret]");
    assert_eq!(
        bench.reveal(got["sealed"]["k"].as_str().unwrap()),
        "sk_live_sealed"
    );
    assert_eq!(got["plain"], r#"{"k":"sk_live_sealed","echo":"[secret]"}"#);
}

#[test]
fn a_secret_that_went_in_is_taken_out_of_a_sealed_document_and_it_stays_json() {
    // What went in, the document the command prints, and what the program reads of one field of it.
    let cases: [(&str, &str, &str, Value); 10] = [
        (
            ":",
            r#"{"k":"sk","a":"x:y","n":2}"#,
            "a",
            json!("x[secret]y"),
        ),
        (
            "\"",
            r#"{"k":"sk","q":"say \"hi\""}"#,
            "q",
            json!("say [secret]hi[secret]"),
        ),
        (
            "1",
            r#"{"k":"sk","Count":1,"Other":2}"#,
            "Count",
            json!("[secret]"),
        ),
        (
            "foo\\",
            r#"{"k":"sk","p":"foo\"bar"}"#,
            "p",
            json!("foo\"bar"),
        ),
        (
            "foo\\",
            r#"{"k":"sk","p":"foo\\bar"}"#,
            "p",
            json!("[secret]bar"),
        ),
        (
            ",",
            r#"{"k":"sk","list":"a,b"}"#,
            "list",
            json!("a[secret]b"),
        ),
        ("}", r#"{"k":"sk","obj":"{x}"}"#, "obj", json!("{x[secret]")),
        (
            "é€",
            r#"{"k":"sk","u":"\u00e9\u20ac!"}"#,
            "u",
            json!("[secret]!"),
        ),
        (
            "a\u{1}b",
            r#"{"k":"sk","c":"a\u0001b"}"#,
            "c",
            json!("[secret]"),
        ),
        (
            "sk_key",
            r#"{"k":"sk","sk_key":"v"}"#,
            "[secret]",
            json!("v"),
        ),
    ];
    for (given, document, name, expected) in cases {
        let bench = bench(&[("PATH", "/usr/bin:/bin"), ("GIVEN", given)]);
        std::fs::write(bench.dir.join("doc.json"), document).unwrap();
        let got = bench
            .run(
                "const vars = { PATH: env.get('PATH'), IN: env.get('GIVEN', { secret: true }) }
                const ran = await process.exec(['cat', 'doc.json'], { env: vars, seal: ['$.k'] })
                return JSON.parse(ran.stdout)",
            )
            .unwrap_or_else(|error| panic!("{given:?}: {error}"));
        assert_eq!(got[name], expected, "{given:?}: {got}");
        assert_eq!(
            bench.reveal(got["k"].as_str().unwrap()),
            "sk",
            "{given:?}: {got}"
        );
        let shown: Vec<String> = got
            .as_object()
            .unwrap()
            .iter()
            .filter(|(key, _)| *key != "k")
            .flat_map(|(key, value)| [key.clone(), value.to_string()])
            .collect();
        for text in shown {
            let text: String = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or(text);
            assert!(
                !text.contains(given),
                "{given:?} reached the program: {got}"
            );
        }
    }
}

#[test]
fn a_capture_that_takes_part_of_a_secret_that_went_in_seals_all_of_it() {
    let bench = bench(&[("PATH", "/usr/bin:/bin"), ("GIVEN", "hunter2")]);
    let got = bench
        .run(
            "const vars = { PATH: env.get('PATH'), PW: env.get('GIVEN', { secret: true }) }
            return (await process.exec(['sh', '-c', 'echo \"pw=$PW\"'], { env: vars, seal: /pw=hunter(\\d)/ })).stdout",
        )
        .unwrap();
    let text = got.as_str().unwrap();
    assert!(!text.contains("hunter"), "{text}");
    let handle = text
        .strip_prefix("pw=")
        .and_then(|rest| rest.strip_suffix('\n'))
        .unwrap();
    assert_eq!(bench.reveal(handle), "hunter2");
}

#[test]
fn fs_read_seals_the_paths_of_a_json_file_and_what_a_pattern_finds_in_text() {
    let bench = bench(&[]);
    // A login cache: the token and the client's secret are secrets, where it signs in and when it expires aren't. The
    // token has what JSON escapes in it.
    let token = "aoaAAAAAGZ\"to\\ken\u{e9}\n";
    let login = json!({
        "startUrl": "https://example.awsapps.com/start",
        "region": "us-east-1",
        "accessToken": token,
        "expiresAt": "2026-12-11T15:00:00Z",
        "clientSecret": "eyJraWQiOiJrZXktMTU2",
        "registration": { "expiresIn": 7_776_000 },
    });
    std::fs::write(
        bench.dir.join("sso.json"),
        serde_json::to_string_pretty(&login).unwrap(),
    )
    .unwrap();
    // A shared credentials file: the keys' IDs are plain, the secret keys and the session token are secrets.
    std::fs::write(
        bench.dir.join("credentials"),
        "[default]\naws_access_key_id = AKIDEXAMPLE\naws_secret_access_key = wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY\n\n[ci]\naws_access_key_id=AKIDCI\naws_secret_access_key=ci/secret+key\naws_session_token = FwoGZXIvYXdzE\n",
    )
    .unwrap();
    let got = bench
        .run(
            "const login = JSON.parse(await fs.read('sso.json', { seal: ['$.accessToken', '$.clientSecret'], encoding: 'utf8' }))
            const ini = await fs.read('credentials', { seal: /^\\s*(?:aws_secret_access_key|aws_session_token)\\s*=\\s*(.+?)\\s*$/m })
            return { login, ini }",
        )
        .unwrap();
    let shown = got.to_string();
    for secret in [
        "aoaAAAAAGZ",
        "eyJraWQiOiJrZXktMTU2",
        "wJalrXUtnFEMI",
        "ci/secret+key",
        "FwoGZXIvYXdzE",
    ] {
        assert!(
            !shown.contains(secret),
            "{secret} reached the program: {shown}"
        );
    }
    assert_eq!(got["login"]["expiresAt"], "2026-12-11T15:00:00Z");
    assert_eq!(
        got["login"]["startUrl"],
        "https://example.awsapps.com/start"
    );
    assert_eq!(got["login"]["registration"]["expiresIn"], 7_776_000);
    // The handle stands for the value the JSON string holds, its escapes undone.
    assert_eq!(
        bench.reveal(got["login"]["accessToken"].as_str().unwrap()),
        token
    );
    assert_eq!(
        bench.reveal(got["login"]["clientSecret"].as_str().unwrap()),
        "eyJraWQiOiJrZXktMTU2"
    );
    // The text keeps everything but the captures, which are handles.
    let ini = got["ini"].as_str().unwrap();
    assert!(
        ini.contains(
            "[default]\naws_access_key_id = AKIDEXAMPLE\naws_secret_access_key = __secret_"
        )
    );
    assert!(ini.contains("[ci]\naws_access_key_id=AKIDCI\naws_secret_access_key=__secret_"));
    let values: Vec<String> = ini
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(_, value)| value.trim())
        .filter(|value| value.starts_with("__secret_"))
        .map(|handle| bench.reveal(handle))
        .collect();
    assert_eq!(
        values,
        [
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            "ci/secret+key",
            "FwoGZXIvYXdzE"
        ]
    );
}

#[test]
fn a_seal_fs_read_cannot_keep_is_an_error_and_never_the_file() {
    let bench = bench(&[]);
    std::fs::write(
        bench.dir.join("token.json"),
        r#"{"token":"sk_live_json","n":1}"#,
    )
    .unwrap();
    std::fs::write(bench.dir.join("notes.txt"), "token = sk_live_notjson\n").unwrap();
    std::fs::write(bench.dir.join("plain.json"), r#"{"n":1}"#).unwrap();
    std::fs::write(bench.dir.join("binary.bin"), b"token=\xffsk_live_binary").unwrap();
    std::fs::write(
        bench.dir.join("escape.json"),
        "{\"token\": \"sk_live_esc\\u0000ape\", \"bad\": \"sk_live_bad\u{1}\"}",
    )
    .unwrap();
    let got = bench
        .run(
            "const attempts = {
              notJson: ['notes.txt', { seal: ['$.token'] }],
              badJson: ['escape.json', { seal: ['$.token'] }],
              notText: ['binary.bin', { seal: /token=(.*)/ }],
              onePath: ['token.json', { seal: '$.token' }],
              notAPath: ['token.json', { seal: ['token'] }],
              notAString: ['token.json', { seal: ['$.token', 7] }],
              aHole: ['token.json', { seal: [, '$.token'] }],
              anObject: ['token.json', { seal: { pattern: 'token\":\"(.*?)\"' } }],
              secretAsText: ['token.json', { secret: 'yes' }],
              secretAsOne: ['token.json', { secret: 1 }],
              both: ['token.json', { secret: true, seal: ['$.token'] }],
              notUtf8: ['token.json', { seal: ['$.token'], encoding: 'latin1' }],
              // Options that aren't an encoding or an object, and seals the host can't see, once read as none.
              pathsAsOptions: ['token.json', ['$.token']],
              patternAsOptions: ['token.json', /token\":\"([^\"]+)\"/],
              trueAsOptions: ['token.json', true],
              inheritedSeal: ['token.json', Object.create({ seal: ['$.token'] })],
              inheritedSecret: ['token.json', Object.create({ secret: true })],
              hiddenSeal: ['token.json', Object.defineProperty({}, 'seal', { value: ['$.token'] })],
              getterSeal: ['token.json', { get seal() { return ['$.token'] } }],
              encodingAsNumber: ['token.json', { encoding: 5 }],
              noPaths: ['token.json', { seal: [] }],
              afterDollar: ['token.json', { seal: ['$foo.token'] }],
            }
            const out = {}
            for (const [name, [path, options]] of Object.entries(attempts)) {
              try {
                out[name] = { read: await fs.read(path, options) }
              } catch (error) {
                out[name] = [error.name, error.message]
              }
            }
            // A path that names nothing seals nothing, and the rest comes in.
            out.nothing = JSON.parse(await fs.read('plain.json', { seal: ['$.missing'] }))
            return out",
        )
        .unwrap();
    let shown = got.to_string();
    assert!(
        !shown.contains("sk_live_json")
            && !shown.contains("sk_live_notjson")
            && !shown.contains("sk_live_binary")
            && !shown.contains("sk_live_esc")
            && !shown.contains("sk_live_bad"),
        "a secret reached the program: {shown}"
    );
    for (name, kind) in [
        ("notJson", "Error"),
        ("badJson", "Error"),
        ("notText", "Error"),
        ("onePath", "TypeError"),
        ("notAPath", "TypeError"),
        ("notAString", "TypeError"),
        ("aHole", "TypeError"),
        ("anObject", "TypeError"),
        ("secretAsText", "TypeError"),
        ("secretAsOne", "TypeError"),
        ("both", "TypeError"),
        ("notUtf8", "TypeError"),
        ("pathsAsOptions", "TypeError"),
        ("patternAsOptions", "TypeError"),
        ("trueAsOptions", "TypeError"),
        ("inheritedSeal", "TypeError"),
        ("inheritedSecret", "TypeError"),
        ("hiddenSeal", "TypeError"),
        ("getterSeal", "TypeError"),
        ("encodingAsNumber", "TypeError"),
        ("noPaths", "TypeError"),
        ("afterDollar", "TypeError"),
    ] {
        assert_eq!(got[name][0], kind, "{name}: {}", got[name]);
    }
    assert_eq!(
        got["notJson"][1],
        format!(
            "{} is not JSON, so its paths can't be sealed",
            bench.dir.join("notes.txt").display()
        )
    );
    assert_eq!(
        got["notText"][1],
        format!(
            "{} is not UTF-8 text, so a pattern can't seal it",
            bench.dir.join("binary.bin").display()
        )
    );
    // Nothing sealed: the plain fields read as they are.
    assert_eq!(got["nothing"]["n"], 1);
}

#[test]
fn fs_read_seals_paths_into_an_array_and_each_value_once() {
    let bench = bench(&[]);
    std::fs::write(
        bench.dir.join("arr.json"),
        r#"[{"secret":"ROOT_ARR_SECRET_0","id":"a"},{"secret":"ROOT_ARR_SECRET_1","id":"b"}]"#,
    )
    .unwrap();
    std::fs::write(
        bench.dir.join("login.json"),
        r#"{"credentials":{"accessToken":"sk_live_overlap"},"a":"sk_live_twice"}"#,
    )
    .unwrap();
    std::fs::write(bench.dir.join("plain.txt"), "nothing to seal").unwrap();
    let got = bench
        .run(
            "const every = JSON.parse(await fs.read('arr.json', { seal: ['$[*].secret'] }))
            const first = JSON.parse(await fs.read('arr.json', { seal: ['$[0].secret'] }))
            const overlap = JSON.parse(await fs.read('login.json', { seal: ['$.credentials', '$.credentials.accessToken', '$.a', '$.a'] }))
            return { every, first, overlap, empty: await fs.read('plain.txt', { seal: /(.*?)/ }) }",
        )
        .unwrap();
    let shown = got.to_string();
    assert!(
        !shown.contains("ROOT_ARR_SECRET_0") && !shown.contains("sk_live_"),
        "a secret reached the program: {shown}"
    );
    assert_eq!(
        bench.reveal(got["every"][0]["secret"].as_str().unwrap()),
        "ROOT_ARR_SECRET_0"
    );
    assert_eq!(
        bench.reveal(got["every"][1]["secret"].as_str().unwrap()),
        "ROOT_ARR_SECRET_1"
    );
    assert_eq!(got["every"][1]["id"], "b");
    assert_eq!(got["first"][1]["secret"], "ROOT_ARR_SECRET_1");
    // Sealed once: the handle stands for the value, never for another handle.
    assert_eq!(
        bench.reveal(
            got["overlap"]["credentials"]["accessToken"]
                .as_str()
                .unwrap()
        ),
        "sk_live_overlap"
    );
    assert_eq!(
        bench.reveal(got["overlap"]["a"].as_str().unwrap()),
        "sk_live_twice"
    );
    // A pattern that matches nothing at every offset seals nothing.
    assert_eq!(got["empty"], "nothing to seal");
}

/// A file larger than a seal takes is read no further than that: a FIFO a writer keeps filling finds its reader gone.
#[cfg(unix)]
#[test]
fn fs_read_with_a_seal_stops_reading_past_what_it_can_seal() {
    let bench = bench(&[]);
    let fifo = bench.dir.join("big.fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let writer = {
        let fifo = fifo.clone();
        thread::spawn(move || {
            let mut file = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
            let chunk = vec![b'x'; 1024 * 1024];
            let mut written = 0usize;
            for _ in 0..70 {
                if std::io::Write::write_all(&mut file, &chunk).is_err() {
                    break;
                }
                written += chunk.len();
            }
            written
        })
    };
    let got = bench
        .run(
            "try { await fs.read('big.fifo', { seal: /(x)/ }); return 'read' } catch (error) { return error.message }",
        )
        .unwrap();
    assert_eq!(
        got,
        format!(
            "{} is larger than 64 MiB, so it can't be sealed",
            fifo.display()
        )
    );
    assert!(
        writer.join().unwrap() < 70 * 1024 * 1024,
        "the whole FIFO was read"
    );
}

/// A runtime with labels on, and a host function `label(value)` that gives the value back labeled.
#[cfg(feature = "labels")]
fn labeled_runtime(bench: &Bench) -> Runtime {
    use psychoscript::{Labels, Verdict};
    bench.runtime().labels(|_| Ok(Verdict::Allow)).globals(|_| {
        [(
            "label",
            HostValue::from(HostFunction::new(|args, _| {
                args.first()
                    .cloned()
                    .unwrap_or_default()
                    .labeled(Labels::new(["test"]))
            })),
        )]
    })
}

#[cfg(feature = "labels")]
#[test]
fn a_labeled_option_that_keeps_a_secret_is_refused_and_not_read_past() {
    let bench = bench(&[]);
    std::fs::write(
        bench.dir.join("token.json"),
        r#"{"token":"sk_live_labeled"}"#,
    )
    .unwrap();
    let outcome = labeled_runtime(&bench).execute(
        "const out = []
        const attempts = [label({ seal: ['$.token'] }), { seal: label(['$.token']) }, { seal: [label('$.token')] }, { secret: label(true) }, { encoding: label('utf8') }]
        for (const options of attempts) {
          try {
            out.push(await fs.read('token.json', options))
          } catch (error) {
            out.push(error.message)
          }
        }
        return out",
    );
    // Without the labels, each would read the file as it is.
    let got = json_of(&outcome);
    assert_eq!(
        got,
        json!([
            "the options of fs.read are a labeled value, which it can't read",
            "seal is a list of JSON paths, such as [\"$.token\"], or a RegExp",
            "seal is a list of JSON paths, such as [\"$.token\"], or a RegExp",
            "fs.read's secret is true or false",
            "fs.read's encoding is a string, such as \"utf8\"",
        ])
    );
}

// ---- streams -----------------------------------------------------------------------------------------------------

#[test]
fn transform_stream_propagates_errors_to_both_sides() {
    let bench = bench(&[]);
    let outcome = bench.runtime().execute(
        "const drain = async (stream) => {
          const out = []
          try {
            for await (const chunk of stream) out.push(chunk)
            return { ok: true, out }
          } catch (error) {
            return { ok: false, name: error.name, message: error.message }
          }
        }
        const syncTransform = await drain(
          ReadableStream.from(['a']).pipeThrough(new TransformStream({
            transform() { throw new Error('boom') },
          })),
        )
        const asyncTransform = await drain(
          ReadableStream.from(['a']).pipeThrough(new TransformStream({
            async transform() { throw new Error('async-boom') },
          })),
        )
        const syncFlush = await drain(
          ReadableStream.from(['a']).pipeThrough(new TransformStream({
            transform(chunk, controller) { controller.enqueue(chunk) },
            flush() { throw new Error('flush-boom') },
          })),
        )
        const asyncFlush = await drain(
          ReadableStream.from(['a']).pipeThrough(new TransformStream({
            async flush() { throw new Error('async-flush-boom') },
          })),
        )
        const syncStart = await drain(
          ReadableStream.from(['a']).pipeThrough(new TransformStream({
            start() { throw new Error('start-boom') },
          })),
        )
        const asyncStart = await drain(
          ReadableStream.from(['a']).pipeThrough(new TransformStream({
            async start() { throw new Error('async-start-boom') },
          })),
        )
        const ctrlErrStream = new TransformStream({
          transform(_chunk, controller) { controller.error(new Error('ctrl-err')) },
        })
        const cw = ctrlErrStream.writable.getWriter()
        const cr = ctrlErrStream.readable.getReader()
        await cw.write('a')
        const ctrlReadErr = await cr.read().then(() => 'ok', (error) => error.message)
        const ctrlWriteErr = await cw.write('b').then(() => 'ok', (error) => error.message)
        const flushCtrlErrStream = new TransformStream({
          flush(controller) { controller.error(new Error('flush-ctrl-err')) },
        })
        const fcw = flushCtrlErrStream.writable.getWriter()
        const fcr = flushCtrlErrStream.readable.getReader()
        const flushCloseErr = await fcw.close().then(() => 'ok', (error) => error.message)
        const flushReadErr = await fcr.read().then(() => 'ok', (error) => error.message)
        let unawaitedTransformCalls = 0
        let unawaitedCancelCalls = 0
        const cancelWithCb = new TransformStream({
          transform(chunk, controller) {
            unawaitedTransformCalls += 1
            controller.enqueue(chunk)
          },
          cancel() { unawaitedCancelCalls += 1 },
        })
        const kcw = cancelWithCb.writable.getWriter()
        const cancelPending = cancelWithCb.readable.cancel(new Error('reader-stopped'))
        const afterUnawaitedCancelWrite = await kcw.write('a').then(() => 'ok', (error) => error.message)
        await cancelPending
        const throwingCancel = new TransformStream({
          cancel() { throw new Error('cancel-boom') },
        })
        const tkw = throwingCancel.writable.getWriter()
        const cancelErr = await throwingCancel.readable.cancel('ignored').then(() => 'ok', (error) => error.message)
        const afterThrowingCancelWrite = await tkw.write('a').then(() => 'ok', (error) => error.message)
        const abortThrowing = new TransformStream({
          cancel() { throw new Error('abort-cancel-boom') },
        })
        const abortErr = await abortThrowing.writable.abort('ignored').then(() => 'ok', (error) => error.message)
        const abortUnlocked = !abortThrowing.writable.locked
        const abortReadableErr = await abortThrowing.readable.getReader().read().then(() => 'ok', (error) => error.message)
        const pipeAbortStream = new TransformStream({
          cancel() { throw new Error('abort-cancel-boom') },
        })
        const failingSource = new ReadableStream({
          pull() { throw new Error('upstream-err') },
        })
        const pipeUpstreamErr = await failingSource.pipeTo(pipeAbortStream.writable).then(() => 'ok', (error) => error.message)
        let flushed = false
        let cancelAfterFlushCalls = 0
        const flushThenBreak = new TransformStream({
          transform(chunk, controller) { controller.enqueue(chunk) },
          flush(controller) {
            flushed = true
            controller.enqueue('footer')
          },
          cancel() { cancelAfterFlushCalls += 1 },
        })
        await ReadableStream.from(['a']).pipeTo(flushThenBreak.writable)
        for await (const _chunk of flushThenBreak.readable) break
        let concurrentCancelCalls = 0
        const concurrentCancel = new TransformStream({
          async cancel() {
            concurrentCancelCalls += 1
            await Promise.resolve()
          },
        })
        await Promise.all([
          concurrentCancel.readable.cancel('r1'),
          concurrentCancel.writable.abort('r2'),
        ])
        let transformCalls = 0
        const termStream = new TransformStream({
          transform(chunk, controller) {
            transformCalls += 1
            controller.enqueue(chunk)
            controller.terminate()
          },
        })
        const tw = termStream.writable.getWriter()
        await tw.write('kept')
        const afterTermWrite = await tw.write('dropped').then(() => 'ok', (error) => error.name)
        const termRead = await drain(termStream.readable)
        const termInFlush = new TransformStream({
          transform(chunk, controller) { controller.enqueue(chunk) },
          flush(controller) {
            controller.enqueue('tail')
            controller.terminate()
          },
        })
        const tfw = termInFlush.writable.getWriter()
        await tfw.write('head')
        const termInFlushClose = await tfw.close().then(() => 'ok', (error) => error.message)
        const termInFlushClosed = await tfw.closed.then(() => 'ok', (error) => error.message)
        const termInFlushRead = await drain(termInFlush.readable)
        const termInFlushPipe = new TransformStream({
          flush(controller) {
            controller.enqueue('end')
            controller.terminate()
          },
        })
        const termInFlushPipeTo = await ReadableStream.from(['a'])
          .pipeTo(termInFlushPipe.writable)
          .then(() => 'ok', (error) => error.message)
        const termInFlushPipeRead = await drain(termInFlushPipe.readable)
        return {
          syncTransform,
          asyncTransform,
          syncFlush,
          asyncFlush,
          syncStart,
          asyncStart,
          ctrlReadErr,
          ctrlWriteErr,
          flushCloseErr,
          flushReadErr,
          unawaitedTransformCalls,
          unawaitedCancelCalls,
          afterUnawaitedCancelWrite,
          cancelErr,
          afterThrowingCancelWrite,
          abortErr,
          abortUnlocked,
          abortReadableErr,
          pipeUpstreamErr,
          flushed,
          cancelAfterFlushCalls,
          concurrentCancelCalls,
          afterTermWrite,
          transformCalls,
          termRead,
          termInFlushClose,
          termInFlushClosed,
          termInFlushRead,
          termInFlushPipeTo,
          termInFlushPipeRead,
        }",
    );
    assert!(
        outcome.warnings.is_empty(),
        "unexpected unhandled rejections/warnings: {:?}",
        outcome.warnings
    );
    assert_eq!(
        json_of(&outcome),
        json!({
            "syncTransform": { "ok": false, "name": "Error", "message": "boom" },
            "asyncTransform": { "ok": false, "name": "Error", "message": "async-boom" },
            "syncFlush": { "ok": false, "name": "Error", "message": "flush-boom" },
            "asyncFlush": { "ok": false, "name": "Error", "message": "async-flush-boom" },
            "syncStart": { "ok": false, "name": "Error", "message": "start-boom" },
            "asyncStart": { "ok": false, "name": "Error", "message": "async-start-boom" },
            "ctrlReadErr": "ctrl-err",
            "ctrlWriteErr": "ctrl-err",
            "flushCloseErr": "flush-ctrl-err",
            "flushReadErr": "flush-ctrl-err",
            "unawaitedTransformCalls": 0,
            "unawaitedCancelCalls": 1,
            "afterUnawaitedCancelWrite": "reader-stopped",
            "cancelErr": "cancel-boom",
            "afterThrowingCancelWrite": "cancel-boom",
            "abortErr": "abort-cancel-boom",
            "abortUnlocked": true,
            "abortReadableErr": "abort-cancel-boom",
            "pipeUpstreamErr": "upstream-err",
            "flushed": true,
            "cancelAfterFlushCalls": 0,
            "concurrentCancelCalls": 1,
            "afterTermWrite": "TypeError",
            "transformCalls": 1,
            "termRead": { "ok": true, "out": ["kept"] },
            "termInFlushClose": "ok",
            "termInFlushClosed": "ok",
            "termInFlushRead": { "ok": true, "out": ["head", "tail"] },
            "termInFlushPipeTo": "ok",
            "termInFlushPipeRead": { "ok": true, "out": ["a", "end"] },
        })
    );
}

#[test]
fn readable_stream_tee_handles_branch_cancellation_and_errors() {
    let bench = bench(&[]);
    let outcome = bench.runtime().execute(
        "const drain = async (stream) => {
          const out = []
          for await (const chunk of stream) out.push(chunk)
          return out
        }
        let pulls1 = 0
        let cancel1 = null
        const s1 = new ReadableStream({
          pull(controller) {
            pulls1 += 1
            if (pulls1 <= 3) controller.enqueue('c' + pulls1)
            else controller.close()
          },
          cancel(reason) { cancel1 = reason },
        })
        const [a1, b1] = s1.tee()
        await a1.cancel('drop-a')
        const out1 = await drain(b1)

        let pulls2 = 0
        const s2 = new ReadableStream({
          pull(controller) {
            pulls2 += 1
            if (pulls2 <= 4) controller.enqueue(pulls2)
            else controller.close()
          },
        })
        const [a2, b2] = s2.tee()
        let first2
        for await (const chunk of a2) { first2 = chunk; break }
        const out2 = await drain(b2)

        let cancelOrder1 = null
        const s3 = new ReadableStream({
          pull(controller) { controller.enqueue('x') },
          cancel(reason) { cancelOrder1 = reason },
        })
        const [a3, b3] = s3.tee()
        await a3.cancel('r1')
        const midCancel3 = cancelOrder1
        await b3.cancel('r2')

        let cancelOrder2 = null
        const s4 = new ReadableStream({
          pull(controller) { controller.enqueue('x') },
          cancel(reason) { cancelOrder2 = reason },
        })
        const [a4, b4] = s4.tee()
        await b4.cancel('r2')
        await a4.cancel('r1')

        const s5 = new ReadableStream({
          cancel() { throw new Error('src-cancel-boom') },
        })
        const [a5, b5] = s5.tee()
        await a5.cancel('r1')
        const cancelErr5 = await b5.cancel('r2').then(() => 'ok', (error) => error.message)

        let asyncPulls = 0
        const s6 = new ReadableStream({
          async pull(controller) {
            asyncPulls += 1
            await time.sleep(1)
            if (asyncPulls <= 2) controller.enqueue('tick' + asyncPulls)
            else controller.close()
          },
        })
        const [a6, b6] = s6.tee()
        const out6a = await drain(a6)
        const out6b = await drain(b6)

        let midPulls = 0
        let releasePull
        const s6b = new ReadableStream({
          pull(controller) {
            midPulls += 1
            if (midPulls === 1) {
              return new Promise((resolve) => {
                releasePull = () => {
                  controller.enqueue('delayed')
                  controller.close()
                  resolve()
                }
              })
            }
            controller.close()
          },
        })
        const [a6b, b6b] = s6b.tee()
        const r6b = b6b.getReader()
        const pendingRead6 = r6b.read()
        await Promise.resolve()
        await a6b.cancel('mid-pull')
        releasePull()
        const delayed6 = await pendingRead6
        const done6 = await r6b.read()

        let errCtrl
        const s7 = new ReadableStream({
          start(controller) {
            errCtrl = controller
            controller.enqueue('first')
          },
        })
        const [a7, b7] = s7.tee()
        await a7.cancel('done-with-a')
        await Promise.resolve()
        errCtrl.error(new Error('upstream-boom'))
        await Promise.resolve()
        const err7 = await b7.getReader().read().then(() => 'ok', (error) => error.message)

        return {
          pulls1,
          cancel1,
          out1,
          pulls2,
          first2,
          out2,
          midCancel3,
          cancelOrder1,
          cancelOrder2,
          cancelErr5,
          asyncPulls,
          out6a,
          out6b,
          delayed6,
          done6,
          err7,
        }",
    );
    assert!(
        outcome.warnings.is_empty(),
        "unexpected unhandled rejections/warnings: {:?}",
        outcome.warnings
    );
    assert_eq!(
        json_of(&outcome),
        json!({
            "pulls1": 4,
            "cancel1": null,
            "out1": ["c1", "c2", "c3"],
            "pulls2": 5,
            "first2": 1,
            "out2": [1, 2, 3, 4],
            "midCancel3": null,
            "cancelOrder1": ["r1", "r2"],
            "cancelOrder2": ["r1", "r2"],
            "cancelErr5": "src-cancel-boom",
            "asyncPulls": 3,
            "out6a": ["tick1", "tick2"],
            "out6b": ["tick1", "tick2"],
            "delayed6": { "value": "delayed", "done": false },
            "done6": { "done": true },
            "err7": "upstream-boom",
        })
    );
}

#[test]
fn pipe_to_and_pipe_through_do_not_leak_locks_on_locked_or_invalid_endpoints() {
    let bench = bench(&[]);
    let outcome = bench.runtime().execute(
        r#"
        // 1. pipeTo into an already-locked destination must not lock the source.
        const src1 = ReadableStream.from(['a', 'b'])
        const dst1 = new WritableStream()
        const heldWriter = dst1.getWriter()
        const lockedDstErr = await src1.pipeTo(dst1).then(() => 'ok', (error) => error.name)
        const src1StillUnlocked = !src1.locked
        const dst1StillLocked = dst1.locked
        const src1Read = []
        for await (const chunk of src1) src1Read.push(chunk)
        heldWriter.releaseLock()

        // 2. pipeTo into a non-WritableStream must not lock the source.
        const src2 = ReadableStream.from(['x'])
        const badDstErr = await src2.pipeTo(null).then(() => 'ok', (error) => error.name)
        const src2StillUnlocked = !src2.locked

        // 3. pipeTo from an already-locked source must not lock the destination.
        const src3 = ReadableStream.from(['c'])
        const dst3 = new WritableStream()
        const heldReader = src3.getReader()
        const lockedSrcErr = await src3.pipeTo(dst3).then(() => 'ok', (error) => error.name)
        const dst3StillUnlocked = !dst3.locked
        heldReader.releaseLock()

        // 4. Re-entrant getWriter() locking the source must release the writer lock on failure.
        const src4 = ReadableStream.from(['d'])
        const dst4 = new WritableStream()
        const reentrant = {
          getWriter() {
            const writer = dst4.getWriter()
            src4.getReader()
            return writer
          },
        }
        const reentrantErr = await src4.pipeTo(reentrant).then(() => 'ok', (error) => error.name)
        const dst4UnlockedAfterReentrant = !dst4.locked

        // 5. pipeThrough throws synchronously on locked source or locked writable without leaking locks.
        const src5 = ReadableStream.from(['e'])
        const tf5 = new TransformStream()
        const tfWriter = tf5.writable.getWriter()
        let throughLockedDstErr = 'ok'
        try { src5.pipeThrough(tf5) } catch (error) { throughLockedDstErr = error.name }
        const src5Unlocked = !src5.locked
        const tf5StillLocked = tf5.writable.locked
        tfWriter.releaseLock()

        const src6 = ReadableStream.from(['f'])
        const tf6 = new TransformStream()
        const src6Reader = src6.getReader()
        let throughLockedSrcErr = 'ok'
        try { src6.pipeThrough(tf6) } catch (error) { throughLockedSrcErr = error.name }
        const tf6WritableUnlocked = !tf6.writable.locked
        const src6StillLocked = src6.locked
        src6Reader.releaseLock()

        let throughBadErr = 'ok'
        try { src5.pipeThrough(null) } catch (error) { throughBadErr = error.name }
        let throughMissingReadableErr = 'ok'
        try { src5.pipeThrough({ writable: new WritableStream() }) } catch (error) { throughMissingReadableErr = error.name }
        const src5StillUnlocked = !src5.locked

        return {
          lockedDstErr,
          src1StillUnlocked,
          dst1StillLocked,
          src1Read,
          badDstErr,
          src2StillUnlocked,
          lockedSrcErr,
          dst3StillUnlocked,
          reentrantErr,
          dst4UnlockedAfterReentrant,
          throughLockedDstErr,
          src5Unlocked,
          tf5StillLocked,
          throughLockedSrcErr,
          tf6WritableUnlocked,
          src6StillLocked,
          throughBadErr,
          throughMissingReadableErr,
          src5StillUnlocked,
        }
        "#,
    );
    assert!(
        outcome.warnings.is_empty(),
        "unexpected unhandled rejections/warnings: {:?}",
        outcome.warnings
    );
    assert_eq!(
        json_of(&outcome),
        json!({
            "lockedDstErr": "TypeError",
            "src1StillUnlocked": true,
            "dst1StillLocked": true,
            "src1Read": ["a", "b"],
            "badDstErr": "TypeError",
            "src2StillUnlocked": true,
            "lockedSrcErr": "TypeError",
            "dst3StillUnlocked": true,
            "reentrantErr": "TypeError",
            "dst4UnlockedAfterReentrant": true,
            "throughLockedDstErr": "TypeError",
            "src5Unlocked": true,
            "tf5StillLocked": true,
            "throughLockedSrcErr": "TypeError",
            "tf6WritableUnlocked": true,
            "src6StillLocked": true,
            "throughBadErr": "TypeError",
            "throughMissingReadableErr": "TypeError",
            "src5StillUnlocked": true,
        })
    );
}

#[cfg(feature = "fetch")]
#[test]
fn response_clone_survives_cancelling_one_copy_and_drains_cleanly() {
    let (base, _log) = serve_with(|_seen, stream| {
        stream.write_all(
            b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\nconnection: close\r\n\r\nhello world",
        )?;
        stream.flush()
    });
    let bindings = json!({ "base": base });
    let bench = bench(&[]);
    let runtime = bench.runtime();
    let (mut session, started) = runtime.session(
        r#"
        let res = null
        let copy = null
        return {
          cancelOneAndReadClone: async () => {
            res = await fetch(base + '/body')
            copy = res.clone()
            await res.body.cancel()
            return await copy.text()
          },
          readBothClones: async () => {
            res = await fetch(base + '/body')
            copy = res.clone()
            return [await res.text(), await copy.text()]
          },
        }
        "#,
        &ProgramOptions::new().bindings(bindings.as_object().unwrap().clone()),
    );
    assert_ok(&started);

    assert_eq!(
        json_of(&session.call("cancelOneAndReadClone", &[])),
        "hello world"
    );
    session
        .save()
        .expect("reading the surviving clone releases the response body");

    assert_eq!(
        json_of(&session.call("readBothClones", &[])),
        json!(["hello world", "hello world"])
    );
    session
        .save()
        .expect("reading both clones releases the response body");
}

#[cfg(feature = "compression")]
#[test]
fn tee_cancels_underlying_compression_stream_only_when_both_branches_cancel() {
    let bench = bench(&[]);
    let runtime = bench.runtime();
    let (mut session, started) = runtime.session(
        r#"
        // Keep the stream and both branches reachable across session.save() to prove SuspendGuard release.
        let cs = null
        let a = null
        let b = null
        return {
          open: () => {
            cs = new CompressionStream('gzip')
            ;[a, b] = cs.readable.tee()
          },
          cancelFirst: async () => { await a.cancel('r1') },
          cancelSecond: async () => { await b.cancel('r2') },
        }
        "#,
        &ProgramOptions::new(),
    );
    assert_ok(&started);

    assert_ok(&session.call("open", &[]));
    let err = session
        .save()
        .expect_err("an open teed compression stream blocks save");
    assert!(err.message.contains("active resource"), "{}", err.message);

    assert_ok(&session.call("cancelFirst", &[]));
    let err = session
        .save()
        .expect_err("cancelling only one branch keeps the compression stream live");
    assert!(err.message.contains("active resource"), "{}", err.message);

    assert_ok(&session.call("cancelSecond", &[]));
    session
        .save()
        .expect("cancelling both branches closes the compression stream and releases its guard");
}

// ---- compression -------------------------------------------------------------------------------------------------

#[cfg(feature = "compression")]
#[test]
fn compression_streams_round_trip_and_a_zip_reads_back() {
    let bench = bench(&[]);
    let got = bench
        .run(
            "const text = 'psychoscript '.repeat(2000)
            const packed = []
            for await (const chunk of ReadableStream.from([text.slice(0, 5000), text.slice(5000)]).pipeThrough(new TextEncoderStream()).pipeThrough(new CompressionStream('gzip'))) packed.push(chunk)
            let size = 0
            for (const chunk of packed) size += chunk.length
            let unpacked = ''
            for await (const chunk of ReadableStream.from(packed).pipeThrough(new DecompressionStream('gzip')).pipeThrough(new TextDecoderStream())) unpacked += chunk
            const archive = await zip.create([{ name: 'index.js', data: 'export const a = 1\\n' }, { name: 'bin/run', data: new Uint8Array([35, 33]), mode: 0o755 }])
            const entries = await zip.read(archive)
            let bad
            try { new CompressionStream('brotli') } catch (error) { bad = error.name }
            return [size < text.length / 10, unpacked === text, entries.map((entry) => [entry.name, entry.data.length, entry.mode & 0o777]), [archive[0], archive[1]], bad]",
        )
        .unwrap();
    assert_eq!(
        got,
        json!([
            true,
            true,
            [["index.js", 19, 0o644], ["bin/run", 2, 0o755]],
            [0x50, 0x4b],
            "TypeError"
        ])
    );
}

#[cfg(feature = "compression")]
#[test]
fn decompression_stream_errors_surface_through_pipe_through() {
    let bench = bench(&[]);
    let runtime = bench.runtime();
    let code = r#"
      // Keep the stream reachable across session.save() so saving proves its SuspendGuard was released.
      let held = null
      const readAll = async (stream) => {
        try {
          for await (const _ of stream) {}
          return { ok: true }
        } catch (error) {
          return { ok: false, name: error.name, message: error.message }
        }
      }
      return {
        corrupt: async () => {
          held = new DecompressionStream('gzip')
          return readAll(ReadableStream.from([new Uint8Array(16)]).pipeThrough(held))
        },
        badChunk: async () => {
          held = new DecompressionStream('gzip')
          return readAll(ReadableStream.from([42]).pipeThrough(held))
        },
        truncated: async () => {
          const packed = []
          for await (const chunk of ReadableStream.from(['hello world '.repeat(20)])
            .pipeThrough(new TextEncoderStream())
            .pipeThrough(new CompressionStream('gzip'))) {
            packed.push(chunk)
          }
          const total = packed.reduce((sum, chunk) => sum + chunk.length, 0)
          const full = new Uint8Array(total)
          let at = 0
          for (const chunk of packed) {
            full.set(chunk, at)
            at += chunk.length
          }
          held = new DecompressionStream('gzip')
          return readAll(
            ReadableStream.from([full.slice(0, full.length - 4)])
              .pipeThrough(held)
              .pipeThrough(new TextDecoderStream()),
          )
        },
      }
    "#;
    let (mut session, started) = runtime.session(code, &ProgramOptions::new());
    assert_ok(&started);

    let corrupt = json_of(&session.call("corrupt", &[]));
    assert_eq!(corrupt["ok"], false);
    assert_eq!(corrupt["name"], "TypeError");
    assert!(
        corrupt["message"]
            .as_str()
            .unwrap()
            .contains("not valid for the format"),
        "{corrupt}"
    );
    session
        .save()
        .expect("corrupt stream releases its suspend guard even while reachable");

    let bad_chunk = json_of(&session.call("badChunk", &[]));
    assert_eq!(bad_chunk["ok"], false);
    assert_eq!(bad_chunk["name"], "TypeError");
    session
        .save()
        .expect("non-byte chunk error releases its suspend guard even while reachable");

    let truncated = json_of(&session.call("truncated", &[]));
    assert_eq!(truncated["ok"], false);
    assert_eq!(truncated["name"], "TypeError");
    assert!(
        truncated["message"]
            .as_str()
            .unwrap()
            .contains("ends before the format does"),
        "{truncated}"
    );
    session
        .save()
        .expect("truncated stream releases its suspend guard even while reachable");
}

// ---- fetch -------------------------------------------------------------------------------------------------------

#[cfg(feature = "fetch")]
#[test]
fn fetch_gets_a_response_with_its_status_headers_and_body() {
    let (base, log) = serve(|seen| match seen.path.as_str() {
        "/json" => Reply::json(&json!({ "ok": true, "items": [1, 2] })),
        _ => Reply {
            status: 404,
            headers: vec![("x-reason".to_owned(), "nothing here".to_owned())],
            body: vec![b"missing".to_vec()],
        },
    });
    let bench = bench(&[]);
    let got = bench
        .run_with(
            "const found = await fetch(base + '/json', { headers: { accept: 'application/json' } })
            const missing = await fetch(new Request(base + '/other'))
            return [
              found.status, found.ok, found.headers.get('content-type'), await found.json(), found.bodyUsed, found.url === base + '/json',
              missing.status, missing.ok, missing.headers.get('x-reason'), await missing.text(), found instanceof Response,
            ]",
            json!({ "base": base }),
        )
        .unwrap();
    assert_eq!(
        got,
        json!([200, true, "application/json", { "ok": true, "items": [1, 2] }, true, true, 404, false, "nothing here", "missing", true])
    );
    let seen = log.lock().unwrap();
    assert_eq!(seen[0].headers.get("accept").unwrap(), "application/json");
    assert_eq!(
        seen[0].headers.get("user-agent").unwrap(),
        "psychoscript-std-test"
    );
}

#[cfg(feature = "fetch")]
#[test]
fn a_handle_goes_out_as_its_bytes_and_a_sealed_path_comes_back_as_a_handle() {
    let (base, log) = serve(|_| {
        Reply::json(
            &json!({ "id": "we_1", "secret": "whsec_p4ssw0rd", "nested": { "keys": ["k-one", "k-two"] } }),
        )
    });
    let bench = bench(&[("API_KEY", "sk_live_abc123")]);
    let got = bench
        .run_with(
            "const key = env.get('API_KEY', { secret: true })
            const response = await fetch(base + '/v1/endpoints?trace=' + key, {
              method: 'POST',
              headers: { authorization: 'Bearer ' + key, 'content-type': 'application/json' },
              body: JSON.stringify({ url: 'https://example.com/hook', token: key }),
              seal: ['$.secret', '$.nested.keys[*]'],
            })
            const made = await response.json()
            return [made, key, response.headers.get('content-length')]",
            json!({ "base": base }),
        )
        .unwrap();
    // The program saw handles: in what it sent, and in what came back.
    let shown = got.to_string();
    for secret in ["sk_live_abc123", "whsec_p4ssw0rd", "k-one", "k-two"] {
        assert!(
            !shown.contains(secret),
            "{secret} reached the program: {shown}"
        );
    }
    assert_eq!(got[0]["id"], "we_1");
    assert_eq!(
        bench.reveal(got[0]["secret"].as_str().unwrap()),
        "whsec_p4ssw0rd"
    );
    assert_eq!(
        bench.reveal(got[0]["nested"]["keys"][1].as_str().unwrap()),
        "k-two"
    );
    assert_eq!(got[2], Value::Null);
    // The server saw the bytes, where the handle stood.
    let seen = log.lock().unwrap();
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].path, "/v1/endpoints?trace=sk_live_abc123");
    assert_eq!(
        seen[0].headers.get("authorization").unwrap(),
        "Bearer sk_live_abc123"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&seen[0].body).unwrap(),
        json!({ "url": "https://example.com/hook", "token": "sk_live_abc123" })
    );
    assert_eq!(
        seen[0].headers.get("content-length").unwrap(),
        &seen[0].body.len().to_string()
    );
}

#[cfg(feature = "fetch")]
#[test]
fn fetch_refuses_a_seal_it_cannot_read_and_seals_what_a_pattern_finds() {
    let (base, log) = serve(|_| Reply::text(200, "client_id=app\nclient_secret=cs_live_abc\n"));
    let bench = bench(&[]);
    let got = bench
        .run_with(
            "let refused
            try { await fetch(base, { seal: '$.client_secret' }) } catch (error) { refused = [error.name, error.message] }
            const text = await (await fetch(base, { seal: /client_secret=(.+)/ })).text()
            let withheld
            try { await (await fetch(base, { seal: ['$.client_secret'] })).text() } catch (error) { withheld = error.message }
            let rootless
            try { await fetch(base, { seal: ['$client_secret'] }) } catch (error) { rootless = error.name }
            return { refused, text, withheld, rootless }",
            json!({ "base": base }),
        )
        .unwrap();
    assert!(
        !got.to_string().contains("cs_live_abc"),
        "the secret reached the program: {got}"
    );
    // A path whose first step doesn't follow "$" used to read as "$", or as a path to something else.
    assert_eq!(got["rootless"], "TypeError");
    // A seal that isn't a list or a RegExp used to be no seal, and the answer came in as it is.
    assert_eq!(got["refused"][0], "TypeError");
    let text = got["text"].as_str().unwrap();
    let handle = text
        .strip_prefix("client_id=app\nclient_secret=")
        .and_then(|rest| rest.strip_suffix('\n'))
        .unwrap();
    assert_eq!(bench.reveal(handle), "cs_live_abc");
    assert!(
        got["withheld"]
            .as_str()
            .unwrap()
            .contains("the response is not JSON, so its paths can't be sealed"),
        "{got}"
    );
    // The refused ones never left.
    assert_eq!(log.lock().unwrap().len(), 2);
}

#[cfg(feature = "fetch")]
#[test]
fn fetch_seals_a_path_into_a_response_that_is_an_array() {
    let (base, _log) = serve(|_| Reply::text(200, r#"[{"secret":"ROOT_ARR_SECRET_0","id":"a"}]"#));
    let bench = bench(&[]);
    let got = bench
        .run_with(
            "const every = await (await fetch(base, { seal: ['$[*].secret'] })).json()
            const first = await (await fetch(base, { seal: ['$[0].secret'] })).json()
            return { every, first }",
            json!({ "base": base }),
        )
        .unwrap();
    assert!(
        !got.to_string().contains("ROOT_ARR_SECRET_0"),
        "the secret reached the program: {got}"
    );
    assert_eq!(got["every"][0]["id"], "a");
    assert_eq!(
        bench.reveal(got["first"][0]["secret"].as_str().unwrap()),
        "ROOT_ARR_SECRET_0"
    );
}

#[cfg(feature = "fetch")]
#[test]
fn a_secret_is_written_into_a_request_the_way_the_text_around_it_takes_it() {
    let (base, log) = serve(|_| Reply::text(200, "ok"));
    // A secret with everything in it that means something to JSON, to a form or to a URL.
    let secret = "p\"a\\ss w&rd=é/#?\n";
    let bench = bench(&[("API_KEY", secret)]);
    bench
        .run_with(
            "const key = env.get('API_KEY', { secret: true })
            await fetch(base + '/v1/keys/' + key + '?token=' + key, {
              method: 'POST',
              headers: { 'content-type': 'application/json', 'x-key': 'k' },
              body: JSON.stringify({ token: key, auth: 'Bearer ' + key, list: [key], n: 1 }),
            })
            await fetch(base + '/form', { method: 'POST', body: new URLSearchParams({ user: 'app', password: key }) })
            const form = new FormData()
            form.append('metadata', new Blob([JSON.stringify({ text: key })], { type: 'application/json' }))
            form.append('plain', key)
            await fetch(base + '/upload', { method: 'PUT', body: form })
            await fetch(base + '/text', { method: 'POST', body: 'as it is: ' + key })",
            json!({ "base": base }),
        )
        .unwrap();
    let seen = log.lock().unwrap();
    // In the URL every byte that isn't a letter, a digit or one of -._~ is percent-encoded.
    let encoded = "p%22a%5Css%20w%26rd%3D%C3%A9%2F%23%3F%0A";
    assert_eq!(seen[0].path, format!("/v1/keys/{encoded}?token={encoded}"));
    // Inside a string of a JSON body it is the string's content: the document parses back to the secret.
    assert_eq!(
        serde_json::from_slice::<Value>(&seen[0].body).unwrap(),
        json!({ "token": secret, "auth": format!("Bearer {secret}"), "list": [secret], "n": 1 })
    );
    // In a form body it is form-encoded.
    assert_eq!(
        String::from_utf8(seen[1].body.clone()).unwrap(),
        "user=app&password=p%22a%5Css+w%26rd%3D%C3%A9%2F%23%3F%0A"
    );
    // In a multipart body each part is what its own type says: JSON in the one, bytes as they are in the other.
    let upload = String::from_utf8(seen[2].body.clone()).unwrap();
    let metadata = &upload[upload.find("\r\n\r\n").unwrap() + 4..];
    let metadata = &metadata[..metadata.find("\r\n--").unwrap()];
    assert_eq!(
        serde_json::from_str::<Value>(metadata).unwrap(),
        json!({ "text": secret })
    );
    // A secret's bytes go in after the form is made, so a line break in them stays the secret's own.
    assert!(
        upload.contains(&format!("name=\"plain\"\r\n\r\n{secret}\r\n")),
        "{upload}"
    );
    // A body of any other type takes the bytes as they are.
    assert_eq!(
        String::from_utf8(seen[3].body.clone()).unwrap(),
        format!("as it is: {secret}")
    );
    for request in seen.iter() {
        assert_eq!(
            request.headers.get("content-length").unwrap(),
            &request.body.len().to_string()
        );
    }
}

#[cfg(feature = "fetch")]
#[test]
fn a_form_goes_out_as_multipart_and_a_secret_in_it_as_its_bytes() {
    let (base, log) = serve(|_| Reply::text(200, "stored"));
    let bench = bench(&[("API_KEY", "sk_live_abc123")]);
    let got = bench
        .run_with(
            "const key = env.get('API_KEY', { secret: true })
            const form = new FormData()
            form.append('metadata', new Blob([JSON.stringify({ main: 'index.js', token: key })], { type: 'application/json' }))
            form.append('index.js', new File(['export default {}'], 'index.js', { type: 'application/javascript+module' }))
            form.append('note', 'two\\nlines')
            form.append('a \"quoted\" name', 'x')
            const response = await fetch(base + '/upload', { method: 'PUT', body: form })
            return [response.status, await response.text()]",
            json!({ "base": base }),
        )
        .unwrap();
    assert_eq!(got, json!([200, "stored"]));
    let seen = log.lock().unwrap();
    let kind = seen[0].headers.get("content-type").unwrap();
    let boundary = kind.strip_prefix("multipart/form-data; boundary=").unwrap();
    let body = String::from_utf8(seen[0].body.clone()).unwrap();
    // A Blob is a file named "blob", a File keeps its name and type, and the handle went out as the secret.
    let parts = [
        "Content-Disposition: form-data; name=\"metadata\"; filename=\"blob\"\r\nContent-Type: application/json\r\n\r\n{\"main\":\"index.js\",\"token\":\"sk_live_abc123\"}\r\n",
        "Content-Disposition: form-data; name=\"index.js\"; filename=\"index.js\"\r\nContent-Type: application/javascript+module\r\n\r\nexport default {}\r\n",
        // A line break in text is CRLF on the wire, and a quote in a name is escaped.
        "Content-Disposition: form-data; name=\"note\"\r\n\r\ntwo\r\nlines\r\n",
        "Content-Disposition: form-data; name=\"a %22quoted%22 name\"\r\n\r\nx\r\n",
    ];
    let mut expected = String::new();
    for part in parts {
        expected.push_str(&format!("--{boundary}\r\n{part}"));
    }
    expected.push_str(&format!("--{boundary}--\r\n"));
    assert_eq!(body, expected);
    // The length is the length of what went out, with the secret in it.
    assert_eq!(
        seen[0].headers.get("content-length").unwrap(),
        &seen[0].body.len().to_string()
    );
}

#[cfg(feature = "fetch")]
#[test]
fn blobs_files_and_forms_read_back_what_was_put_in() {
    let bench = bench(&[]);
    let got = bench
        .run(
            "const blob = new Blob(['ab', new Uint8Array([99]), new Blob(['d'])], { type: 'Text/Plain' })
            const file = new File([blob, '!'], 'note.txt', { type: 'text/plain', lastModified: 7 })
            const form = new FormData()
            form.append('a', '1')
            form.append('a', '2')
            form.append('file', file)
            form.append('data', blob, 'data.bin')
            form.set('a', '3')
            // A form survives a round trip through a body, and so does a form sent as text.
            const back = await new Request('http://localhost/', { method: 'POST', body: form }).formData()
            const sent = back.get('file')
            const plain = await new Response('x=1&y=two+words', { headers: { 'content-type': 'application/x-www-form-urlencoded' } }).formData()
            const response = new Response(blob)
            let refused
            try { await new Response('x').formData() } catch (error) { refused = error.name }
            return {
              blob: [blob.size, blob.type, await blob.text(), await blob.slice(1, 3).text(), [...(await blob.bytes())]],
              file: [file.name, file.size, file.lastModified, file instanceof Blob],
              form: [[...form.keys()], form.get('a'), form.getAll('a').length, form.has('data'), form.get('nothing')],
              back: [[...back.keys()], sent.name, sent.type, await sent.text(), back.get('data').name, back.get('a')],
              plain: [...plain],
              response: [response.headers.get('content-type'), await (await response.blob()).text()],
              refused,
            }",
        )
        .unwrap();
    assert_eq!(
        got,
        json!({
            "blob": [4, "text/plain", "abcd", "bc", [97, 98, 99, 100]],
            "file": ["note.txt", 5, 7, true],
            "form": [["a", "file", "data"], "3", 1, true, null],
            "back": [["a", "file", "data"], "note.txt", "text/plain", "abcd!", "data.bin", "3"],
            "plain": [["x", "1"], ["y", "two words"]],
            "response": ["text/plain", "abcd"],
            "refused": "TypeError",
        })
    );
}

#[cfg(feature = "fetch")]
#[test]
fn a_request_body_streams_up_and_a_response_body_streams_down() {
    let (base, log) = serve(|seen| Reply {
        status: 200,
        headers: Vec::new(),
        body: vec![
            format!("got {} bytes;", seen.body.len()).into_bytes(),
            vec![b'x'; 70_000],
            b"end".to_vec(),
        ],
    });
    let bench = bench(&[]);
    let got = bench
        .run_with(
            "let sent = 0
            const upload = new ReadableStream({
              pull(controller) {
                if (sent === 40) return controller.close()
                sent += 1
                controller.enqueue(new Uint8Array(10_000).fill(sent))
              },
            })
            const response = await fetch(base + '/upload', { method: 'PUT', body: upload, duplex: 'half' })
            let total = 0
            let pieces = 0
            let first = ''
            for await (const chunk of response.body) {
              if (pieces === 0) first = new TextDecoder().decode(chunk.slice(0, 17))
              pieces += 1
              total += chunk.length
            }
            return [first, total, pieces > 1, response.bodyUsed]",
            json!({ "base": base }),
        )
        .unwrap();
    assert_eq!(
        got,
        json!(["got 400000 bytes;", 17 + 70_000 + 3, true, true])
    );
    let seen = log.lock().unwrap();
    assert_eq!(seen[0].headers.get("transfer-encoding").unwrap(), "chunked");
    assert_eq!(seen[0].body.len(), 400_000);
    assert_eq!(seen[0].body[399_999], 40);
}

#[cfg(feature = "fetch")]
#[test]
fn redirects_are_followed_returned_or_refused() {
    let (base, _) = serve(|seen| match seen.path.as_str() {
        "/old" => Reply {
            status: 302,
            headers: vec![("location".to_owned(), "/new".to_owned())],
            body: vec![Vec::new()],
        },
        _ => Reply::text(200, "arrived"),
    });
    let bench = bench(&[]);
    let got = bench
        .run_with(
            "const followed = await fetch(base + '/old')
            const manual = await fetch(base + '/old', { redirect: 'manual' })
            let refused
            try { await fetch(base + '/old', { redirect: 'error' }) } catch (error) { refused = error.name }
            return [followed.status, followed.redirected, followed.url === base + '/new', await followed.text(), manual.status, manual.headers.get('location'), refused]",
            json!({ "base": base }),
        )
        .unwrap();
    assert_eq!(
        got,
        json!([200, true, true, "arrived", 302, "/new", "TypeError"])
    );
}

#[cfg(feature = "fetch")]
#[test]
fn a_request_is_aborted_by_its_signal_and_a_refused_connection_is_a_type_error() {
    // The handler holds its answer until the test is over, so only the abort can end the request.
    let (release, hold) = std::sync::mpsc::channel::<()>();
    let hold = Mutex::new(hold);
    let (base, _) = serve(move |_| {
        // The sender is dropped when the test ends, which is the release.
        hold.lock().unwrap().recv().unwrap_or(());
        Reply::text(200, "too late")
    });
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let bench = bench(&[]);
    let got = bench
        .run_with(
            "const controller = new AbortController()
            const pending = fetch(base + '/slow', { signal: controller.signal })
            controller.abort()
            const names = []
            try { await pending } catch (error) { names.push(error.name) }
            // The manual clock makes the timeout pass at once.
            try { await fetch(base + '/slow', { signal: AbortSignal.timeout(5_000) }) } catch (error) { names.push(error.name) }
            try { await fetch(base + '/slow', { signal: AbortSignal.abort(new Error('never mind')) }) } catch (error) { names.push(error.message) }
            try { await fetch(closed + '/') } catch (error) { names.push(error.name) }
            try { await fetch('ftp://example.com/') } catch (error) { names.push(error.name) }
            try { await fetch(base, { method: 'GET', body: 'x' }) } catch (error) { names.push(error.name) }
            return names",
            json!({ "base": base, "closed": closed }),
        )
        .unwrap();
    assert_eq!(
        got,
        json!([
            "AbortError",
            "TimeoutError",
            "never mind",
            "TypeError",
            "TypeError",
            "TypeError"
        ])
    );
    drop(release);
}

#[cfg(feature = "fetch")]
#[test]
fn abort_signal_cancels_a_response_body_after_headers_arrive() {
    let hold = Gate::default();
    let (base, _) = serve_with({
        let hold = hold.clone();
        move |seen, stream| match seen.path.as_str() {
            "/paused" => {
                stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\n01234",
                )?;
                stream.flush()?;
                hold.wait_released();
                let _ = stream.write_all(b"56789");
                Ok(())
            }
            "/fast" => {
                stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nhello",
                )?;
                stream.flush()
            }
            "/empty" => {
                stream.write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")?;
                stream.flush()
            }
            "/truncated" => {
                stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\nconnection: close\r\n\r\n01234",
                )?;
                stream.flush()
            }
            _ => {
                stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )?;
                stream.flush()
            }
        }
    });

    let bench = bench(&[]);
    let runtime = Runtime::make()
        .clock(bench.std.clock_provider())
        .extension(bench.std.clone())
        .limits(Limits {
            timeout_ms: Some(3_000),
            ..Limits::default()
        });
    let bindings = json!({ "base": base });
    let (mut session, started) = runtime.session(
        r#"
        let keptController = null
        let keptRes = null
        let keptCopy = null
        let keptReader = null
        const catchInfo = async (promise) => {
          try {
            const value = await promise
            return { ok: true, value }
          } catch (error) {
            return error instanceof Error
              ? { ok: false, name: error.name, message: error.message }
              : { ok: false, reason: error }
          }
        }
        return {
          abortDuringText: async () => {
            keptCopy = null
            keptReader = null
            keptController = new AbortController()
            keptRes = await fetch(base + '/paused', { signal: keptController.signal })
            const reading = keptRes.text()
            keptController.abort(new Error('body stop'))
            const err = await catchInfo(reading)
            return { err, listeners: keptController.signal._listeners.length }
          },
          abortDuringStreamRead: async () => {
            keptCopy = null
            keptController = new AbortController()
            keptRes = await fetch(base + '/paused', { signal: keptController.signal })
            keptReader = keptRes.body.getReader()
            const first = new TextDecoder().decode((await keptReader.read()).value)
            const next = keptReader.read()
            keptController.abort(new Error('stream stop'))
            const err = await catchInfo(next)
            const closedErr = await catchInfo(keptReader.closed)
            return { first, err, closedErr, listeners: keptController.signal._listeners.length }
          },
          abortBeforeReadFalsyReason: async () => {
            keptCopy = null
            keptReader = null
            keptController = new AbortController()
            keptRes = await fetch(base + '/fast', { signal: keptController.signal })
            keptController.abort(0)
            const err = await catchInfo(keptRes.text())
            return { err, listeners: keptController.signal._listeners.length }
          },
          abortBufferedClone: async () => {
            keptController = new AbortController()
            keptRes = await fetch(base + '/paused', { signal: keptController.signal })
            keptCopy = keptRes.clone()
            // Pull chunk 1 through copy so it is buffered in keptRes's tee branch queue.
            keptReader = keptCopy.body.getReader()
            const first = new TextDecoder().decode((await keptReader.read()).value)
            keptController.abort(new Error('clone stop'))
            const resErr = await catchInfo(keptRes.body.getReader().read())
            const copyErr = await catchInfo(keptReader.read())
            return { first, resErr, copyErr, listeners: keptController.signal._listeners.length }
          },
          dropUnreadWithLiveSignal: async () => {
            keptRes = null
            keptCopy = null
            keptReader = null
            keptController = new AbortController()
            const res = await fetch(base + '/paused', { signal: keptController.signal })
            return res.status
          },
          transportErrorOnStream: async () => {
            keptCopy = null
            keptController = new AbortController()
            keptRes = await fetch(base + '/truncated', { signal: keptController.signal })
            keptReader = keptRes.body.getReader()
            const chunks = []
            let err = null
            try {
              for (;;) {
                const { value, done } = await keptReader.read()
                if (done) break
                chunks.push(new TextDecoder().decode(value))
              }
            } catch (error) {
              err = error.name
            }
            return { chunks, err, listeners: keptController.signal._listeners.length }
          },
          drainWithSignal: async () => {
            keptCopy = null
            keptReader = null
            keptController = new AbortController()
            keptRes = await fetch(base + '/fast', { signal: keptController.signal })
            const text = await keptRes.text()
            const listeners = keptController.signal._listeners.length
            keptController.abort()
            return { text, listeners }
          },
          emptyWithSignal: async () => {
            keptCopy = null
            keptReader = null
            keptController = new AbortController()
            keptRes = await fetch(base + '/empty', { signal: keptController.signal })
            const hasBody = keptRes.body !== null
            const listeners = keptController.signal._listeners.length
            const text = await keptRes.text()
            keptController.abort()
            return { hasBody, text, listeners }
          },
          cancelStalledRead: async () => {
            keptController = new AbortController()
            keptCopy = null
            keptRes = await fetch(base + '/paused', { signal: keptController.signal })
            keptReader = keptRes.body.getReader()
            const first = new TextDecoder().decode((await keptReader.read()).value)
            const stalled = keptReader.read()
            await keptReader.cancel('done')
            const after = await stalled
            return { first, done: after.done, listeners: keptController.signal._listeners.length }
          },
          abortStreamedUpload: async () => {
            let cancelReason = null
            let preCancelReason = null
            keptController = new AbortController()
            keptRes = null
            keptCopy = null
            keptReader = null
            const body = new ReadableStream({
              pull() { return new Promise(() => {}) },
              cancel(reason) { cancelReason = reason.message },
            })
            const pending = fetch(base + '/paused', { method: 'POST', body, signal: keptController.signal })
            keptController.abort(new Error('upload stop'))
            const err = await catchInfo(pending)
            const preBody = new ReadableStream({
              pull() { return new Promise(() => {}) },
              cancel(reason) { preCancelReason = reason.message },
            })
            const preErr = await catchInfo(fetch(base + '/paused', {
              method: 'POST',
              body: preBody,
              signal: AbortSignal.abort(new Error('pre-aborted')),
            }))
            return { err, cancelReason, preErr, preCancelReason }
          },
        }
        "#,
        &ProgramOptions::new().bindings(bindings.as_object().unwrap().clone()),
    );
    assert_ok(&started);

    let during_text = json_of(&session.call("abortDuringText", &[]));
    assert_eq!(
        during_text,
        json!({ "err": { "ok": false, "name": "Error", "message": "body stop" }, "listeners": 0 })
    );
    session
        .save()
        .expect("abort during text releases suspend guard");

    let during_read = json_of(&session.call("abortDuringStreamRead", &[]));
    assert_eq!(
        during_read,
        json!({
            "first": "01234",
            "err": { "ok": false, "name": "Error", "message": "stream stop" },
            "closedErr": { "ok": false, "name": "Error", "message": "stream stop" },
            "listeners": 0
        })
    );
    session
        .save()
        .expect("abort during stream read releases suspend guard");

    let before_read = json_of(&session.call("abortBeforeReadFalsyReason", &[]));
    assert_eq!(
        before_read,
        json!({ "err": { "ok": false, "reason": 0 }, "listeners": 0 })
    );
    session
        .save()
        .expect("abort before read releases suspend guard");

    let clone = json_of(&session.call("abortBufferedClone", &[]));
    assert_eq!(
        clone,
        json!({
            "first": "01234",
            "resErr": { "ok": false, "name": "Error", "message": "clone stop" },
            "copyErr": { "ok": false, "name": "Error", "message": "clone stop" },
            "listeners": 0
        })
    );
    session
        .save()
        .expect("abort with buffered clone releases suspend guard");

    let dropped_unread = json_of(&session.call("dropUnreadWithLiveSignal", &[]));
    assert_eq!(dropped_unread, json!(200));
    session
        .save()
        .expect("dropped unread response with live signal saves cleanly");

    let transport_err = json_of(&session.call("transportErrorOnStream", &[]));
    assert_eq!(transport_err["err"], json!("TypeError"));
    assert_eq!(transport_err["listeners"], json!(0));
    session
        .save()
        .expect("transport error on stream releases suspend guard");

    let drained = json_of(&session.call("drainWithSignal", &[]));
    assert_eq!(drained, json!({ "text": "hello", "listeners": 0 }));
    session
        .save()
        .expect("drained response with signal saves cleanly");

    let empty = json_of(&session.call("emptyWithSignal", &[]));
    assert_eq!(
        empty,
        json!({ "hasBody": false, "text": "", "listeners": 0 })
    );
    session
        .save()
        .expect("204 response with signal saves cleanly");

    let cancelled = json_of(&session.call("cancelStalledRead", &[]));
    assert_eq!(
        cancelled,
        json!({ "first": "01234", "done": true, "listeners": 0 })
    );
    session
        .save()
        .expect("cancelled stalled read saves cleanly");

    let upload = json_of(&session.call("abortStreamedUpload", &[]));
    assert_eq!(
        upload,
        json!({
            "err": { "ok": false, "name": "Error", "message": "upload stop" },
            "cancelReason": "upload stop",
            "preErr": { "ok": false, "name": "Error", "message": "pre-aborted" },
            "preCancelReason": "pre-aborted"
        })
    );
    session
        .save()
        .expect("aborted streamed upload saves cleanly");

    // AbortSignal.timeout with the real clock must abort a stalled body after headers arrive.
    let real_std = Std::new(Host {
        clock: Clock::system(),
        user_agent: "psychoscript-std-test".to_owned(),
        ..Host::default()
    })
    .unwrap();
    let real_rt = Runtime::make()
        .clock(real_std.clock_provider())
        .extension(real_std)
        .limits(Limits {
            timeout_ms: Some(3_000),
            ..Limits::default()
        });
    let outcome = real_rt.execute_with(
        r#"
        const res = await fetch(base + '/paused', { signal: AbortSignal.timeout(300) })
        try {
          await res.text()
          return 'unexpected'
        } catch (error) {
          return error.name
        }
        "#,
        &ProgramOptions::new().bindings(bindings.as_object().unwrap().clone()),
    );
    assert_eq!(outcome.result.unwrap().to_json(), json!("TimeoutError"));

    hold.release();
}

#[cfg(all(feature = "fetch", feature = "compression"))]
#[test]
fn a_gzipped_response_is_decoded_and_a_body_can_be_piped_through_a_stream() {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(b"squeezed text").unwrap();
    let packed = encoder.finish().unwrap();
    let (base, _) = serve(move |seen| Reply {
        status: 200,
        headers: if seen.path == "/encoded" {
            vec![("content-encoding".to_owned(), "gzip".to_owned())]
        } else {
            Vec::new()
        },
        body: vec![packed.clone()],
    });
    let bench = bench(&[]);
    let got = bench
        .run_with(
            "const encoded = await fetch(base + '/encoded')
            const raw = await fetch(base + '/raw')
            let piped = ''
            for await (const chunk of raw.body.pipeThrough(new DecompressionStream('gzip')).pipeThrough(new TextDecoderStream())) piped += chunk
            const copy = new Response('twice').clone()
            return [await encoded.text(), piped, await copy.text(), await Response.json({ a: 1 }).json(), await new Request(base, { method: 'POST', body: new URLSearchParams({ a: 'b c' }) }).text()]",
            json!({ "base": base }),
        )
        .unwrap();
    assert_eq!(
        got,
        json!(["squeezed text", "squeezed text", "twice", { "a": 1 }, "a=b+c"])
    );
}

#[cfg(feature = "fetch")]
#[test]
fn a_secret_handle_that_is_not_of_this_run_is_refused_before_anything_is_sent() {
    let (base, log) = serve(|_| Reply::text(200, "ok"));
    let bench = bench(&[("TOKEN", "abc")]);
    let handle = bench.secrets.seal(zeroize::Zeroizing::new(b"x".to_vec()));
    // A handle of the same shape with a number nothing was sealed under.
    let forged = handle.replace("_0__", "_41__");
    let got = bench
        .run_with(
            "try { await fetch(base, { headers: { authorization: forged } }) } catch (error) { return [error.name, error.message] }",
            json!({ "base": base, "forged": forged }),
        )
        .unwrap();
    assert_eq!(got[0], "TypeError");
    assert!(
        got[1]
            .as_str()
            .unwrap()
            .contains("has no value in this run")
    );
    assert!(log.lock().unwrap().is_empty());
}

// ---- the extension image, its modules and its parts --------------------------------------------------------------

#[test]
fn extension_boot_image_and_std_imports() {
    let bench = bench(&[]);
    let runtime = bench.runtime();
    // Every run starts from the cached boot image: what one run changes is gone by the next.
    assert_eq!(
        json_of(&runtime.execute(
            "Blob.prototype.extra = 'x'; FormData.prototype.extra = 'y'
            return [new Blob(['a']).extra, new FormData().extra, new Blob(['a']).size]"
        )),
        json!(["x", "y", 1])
    );
    assert_eq!(
        json_of(
            &runtime.execute("return [typeof new Blob(['a']).extra, typeof new FormData().extra]")
        ),
        json!(["undefined", "undefined"])
    );

    // crypto extends the core's crypto when the part is there: the core's two functions and the part's subtle.
    #[cfg(feature = "crypto")]
    {
        let whole = json_of(
            &runtime.execute(
                "return [crypto.randomUUID().length, crypto.getRandomValues(new Uint8Array(4)).length, typeof crypto.subtle.digest]",
            ),
        );
        assert_eq!(whole, json!([36, 4, "function"]));

        let host = bench.std.host().clone();
        let without = Std::without_parts(host, &[Part::Crypto]).unwrap();
        let core = runtime_of(&without);
        // The core's crypto is still there; the part's subtle is not.
        assert_eq!(
            json_of(&core.execute("return [crypto.randomUUID().length, typeof crypto.subtle]")),
            json!([36, "undefined"])
        );
        // The part is also the module its global answers to.
        assert_eq!(
            json_of(&runtime.execute(
                "import value from \"std:crypto\"\nreturn [typeof value.subtle.digest, value === crypto]"
            )),
            json!(["function", true])
        );
        // And the module the part would answer to is not there at all.
        let outcome = core.execute("import c from \"std:crypto\"\nreturn typeof c");
        let message = outcome.result.unwrap_err().message_lossy();
        assert!(
            message.contains("this runtime doesn't provide it."),
            "{message}"
        );
    }

    // Every part a build has is a module alias that loads its global, and no part a build left out answers.
    let host = bench.std.host().clone();
    let cases: [(&str, &str, Part); 4] = [
        ("std:fs", "fs", Part::Fs),
        ("std:env", "env", Part::Env),
        ("std:time", "time", Part::Time),
        ("std:process", "process", Part::Process),
    ];
    for (specifier, global, part) in cases {
        let present =
            format!("import value from \"{specifier}\"\nreturn [typeof value, value === {global}]");
        assert_eq!(
            json_of(&runtime.execute(present.as_str())),
            json!(["object", true]),
            "{specifier}"
        );
        let without = Std::without_parts(host.clone(), &[part]).unwrap();
        let outcome = runtime_of(&without).execute(present.as_str());
        let message = outcome.result.unwrap_err().message_lossy();
        assert!(
            message.contains("this runtime doesn't provide it."),
            "{specifier}: {message}"
        );
    }

    #[cfg(feature = "fetch")]
    {
        let present = "import value from \"std:fetch\"\nreturn [typeof value, value === fetch]";
        assert_eq!(
            json_of(&runtime.execute(present)),
            json!(["function", true])
        );
        let without = Std::without_parts(host.clone(), &[Part::Fetch]).unwrap();
        let outcome = runtime_of(&without).execute(present);
        let message = outcome.result.unwrap_err().message_lossy();
        assert!(
            message.contains("this runtime doesn't provide it."),
            "{message}"
        );
    }

    #[cfg(feature = "compression")]
    {
        let present = "import value from \"std:zip\"\nreturn [typeof value, value === zip]";
        assert_eq!(json_of(&runtime.execute(present)), json!(["object", true]));
        let without = Std::without_parts(host, &[Part::Compression]).unwrap();
        let outcome = runtime_of(&without).execute(present);
        let message = outcome.result.unwrap_err().message_lossy();
        assert!(
            message.contains("this runtime doesn't provide it."),
            "{message}"
        );
    }
}

/// The embedder's own "std:fs", as the README's example makes one: a global and the module alias to it.
#[derive(Clone, Copy)]
struct CustomFs;

impl Extension for CustomFs {
    fn globals(&self, _run: &Run) -> Vec<(String, HostValue)> {
        let read = HostFunction::new(|args, _| {
            let path = args
                .first()
                .and_then(HostValue::as_str)
                .unwrap_or_default()
                .to_owned();
            HostValue::String(format!("custom:{path}").into())
        });
        vec![(
            "fs".to_owned(),
            HostValue::object([("read", HostValue::from(read))]),
        )]
    }

    fn modules(&self) -> Vec<(String, String)> {
        vec![("std:fs".to_owned(), "fs".to_owned())]
    }
}

#[test]
fn without_parts_swaps_fs_for_custom_extension() {
    let bench = bench(&[("REGION", "eu-west-1")]);
    let host = bench.std.host().clone();
    let std = Std::without_parts(host.clone(), &[Part::Fs]).unwrap();
    let runtime = runtime_of(&std).extension(CustomFs);

    let mut code = String::from(
        "import customFs from \"std:fs\"
        return [
          await fs.read('a.txt'), await customFs.read('a.txt'), fs === customFs,
          typeof env.get, typeof process.exec, time.now(), env.get('REGION'),
          typeof fs.list,",
    );
    #[cfg(feature = "fetch")]
    code.push_str("typeof fetch, typeof Request,");
    #[cfg(feature = "crypto")]
    code.push_str("typeof crypto.subtle.digest,");
    #[cfg(feature = "compression")]
    code.push_str("typeof CompressionStream, typeof zip.create,");
    code.push(']');
    let got = json_of(&runtime.execute(code.as_str()));

    let mut expected = Vec::new();
    expected.extend([
        json!("custom:a.txt"),
        json!("custom:a.txt"),
        json!(true),
        json!("function"),
        json!("function"),
        json!(START),
        json!("eu-west-1"),
        // The std's own fs is gone: the custom one has only read.
        json!("undefined"),
    ]);
    #[cfg(feature = "fetch")]
    expected.extend([json!("function"), json!("function")]);
    #[cfg(feature = "crypto")]
    expected.push(json!("function"));
    #[cfg(feature = "compression")]
    expected.extend([json!("function"), json!("function")]);
    assert_eq!(got, json!(expected));

    // The parts an embedder names are deduplicated into the library's own order.
    let picked = Std::with_parts(host, &[Part::Env, Part::Env, Part::Time]).unwrap();
    assert_eq!(picked.parts(), &[Part::Env, Part::Time][..]);
}

// ---- one clock for Date and time ---------------------------------------------------------------------------------

#[test]
fn clock_provider_unifies_date_now_and_time_now() {
    let bench = bench(&[]);
    let got = bench
        .run(
            "const before = [Date.now(), time.now()]
            await time.sleep(12_345)
            return [before, Date.now(), time.now()]",
        )
        .unwrap();
    assert_eq!(got[0], json!([START, START]));
    assert_eq!(got[1], START + 12_345);
    assert_eq!(got[2], START + 12_345);
    assert_eq!(got[1], got[2]);
}

// ---- snapshots keep the library's classes, and its host identity ---------------------------------------------------

#[test]
fn snapshots_preserve_boot_classes_and_enforce_scope_id() {
    let bench = bench(&[("REGION", "us-east-1")]);
    let runtime = bench.runtime();
    let code = r#"
      const blob = new Blob(['ab'], { type: 'text/plain' })
      const file = new File(['cd'], 'note.txt', { type: 'text/plain', lastModified: 7 })
      const form = new FormData()
      form.append('a', '1')
      form.append('file', file)
      const request = typeof Request === 'undefined' ? null : new Request('http://example.com/', { method: 'POST', body: 'x' })
      return {
        check: () => [
          blob instanceof Blob, file instanceof File, file instanceof Blob, form instanceof FormData,
          form.get('a'), form.get('file').name, blob.size, file.name,
          request === null || request instanceof Request,
          request === null ? 'none' : request.method,
        ],
      }
    "#;
    let mut expected = vec![
        json!(true),
        json!(true),
        json!(true),
        json!(true),
        json!("1"),
        json!("note.txt"),
        json!(2),
        json!("note.txt"),
    ];
    if cfg!(feature = "fetch") {
        expected.extend([json!(true), json!("POST")]);
    } else {
        expected.extend([json!(true), json!("none")]);
    }

    let (mut session, started) = runtime.session(code, &ProgramOptions::new());
    assert_ok(&started);
    assert_eq!(json_of(&session.call("check", &[])), json!(expected));
    let saved = session.save().expect("the session saves");

    // The same runtime, the same host: the state restores, and its classes are the library's classes again.
    let mut restored = runtime
        .restore_session(&saved)
        .expect("the same scope restores");
    assert_eq!(json_of(&restored.call("check", &[])), json!(expected));

    // And a resumable program keeps them across suspend and resume.
    let gate = Gate::default();
    let suspendable = with_gates(bench.runtime(), &[("", gate.clone())]);
    let state = suspend_run(
        &suspendable,
        &gate,
        r#"
        const blob = new Blob(['ab'], { type: 'text/plain' })
        const file = new File(['cd'], 'note.txt', { type: 'text/plain', lastModified: 7 })
        const form = new FormData()
        form.append('a', '1')
        const request = typeof Request === 'undefined' ? null : new Request('http://example.com/')
        mark()
        while (held()) {}
        return [
          blob instanceof Blob, file instanceof File, file instanceof Blob, form instanceof FormData,
          form.get('a'), request === null || request instanceof Request,
        ]
        "#,
        "snapshot-classes",
    );
    assert_eq!(
        resume_json(&suspendable, &state),
        json!([true, true, true, true, "1", true])
    );

    // Any change to the host identity is a different host: the state is refused.
    let host = bench.std.host().clone();
    let other_env: BTreeMap<String, String> = host
        .env
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .chain([("EXTRA".to_owned(), "1".to_owned())])
        .collect();
    let variants: Vec<Std> = vec![
        // Fewer parts.
        Std::with_parts(host.clone(), &[Part::Env, Part::Fs]).unwrap(),
        // Other file system roots.
        Std::with_parts(
            host.clone()
                .with_fs_scope(FsScope::roots([bench.dir.clone()])),
            &Part::ALL,
        )
        .unwrap(),
        // Other hosts fetch may reach.
        Std::with_parts(
            host.clone().with_http_scope(HttpScope::scoped()),
            &Part::ALL,
        )
        .unwrap(),
        // Another environment, by name.
        Std::with_parts(host.clone().with_env(Arc::new(other_env)), &Part::ALL).unwrap(),
        // Another working directory.
        Std::with_parts(
            Host {
                cwd: bench.dir.join("elsewhere"),
                ..host.clone()
            },
            &Part::ALL,
        )
        .unwrap(),
    ];
    for (at, std) in variants.iter().enumerate() {
        let their = runtime_of(std);
        assert!(
            their.restore_session(&saved).is_err(),
            "variant {at} restored a state of another host"
        );
    }
}

// ---- what a suspend may not lose ---------------------------------------------------------------------------------

#[cfg(feature = "compression")]
#[test]
fn suspend_guard_blocks_open_compression_stream_until_closed_or_dropped() {
    let bench = bench(&[]);
    let runtime = bench.runtime();
    let code = r#"
      let cs = null
      return {
        open: () => { cs = new CompressionStream('gzip') },
        finish: async () => { const writer = cs.writable.getWriter(); await writer.close() },
        cancel: async () => { await cs.readable.cancel() },
        drop: () => { cs = null },
      }
    "#;
    let (mut session, started) = runtime.session(code, &ProgramOptions::new());
    assert_ok(&started);

    fn refusal(session: &psychoscript::Session, what: &str) {
        let error = session.save().expect_err(what);
        assert!(
            error.message.contains("active resource"),
            "{what}: {}",
            error.message
        );
    }

    // An open codec is host state the VM can't save.
    assert_ok(&session.call("open", &[]));
    refusal(&session, "an open stream blocks the save");
    // Finishing the stream releases it.
    assert_ok(&session.call("finish", &[]));
    session.save().expect("a finished stream saves");

    // Cancelling the readable side releases it too.
    assert_ok(&session.call("open", &[]));
    refusal(&session, "a stream blocks until it is cancelled");
    assert_ok(&session.call("cancel", &[]));
    session.save().expect("a cancelled stream saves");

    // And so does letting the object go: nothing reaches the guard any more.
    assert_ok(&session.call("open", &[]));
    refusal(&session, "a stream blocks while it is reachable");
    assert_ok(&session.call("drop", &[]));
    session.save().expect("a dropped stream saves");

    // A resumable program refuses while the stream is open, and suspends once it is closed.
    let gate = Gate::default();
    let rt = with_gates(bench.runtime(), &[("", gate.clone())]);
    let open = rt.program(
        "const cs = new CompressionStream('gzip')\nmark()\nwhile (held()) {}\nreturn 'done'",
        &ProgramOptions::new().run_id("compress-open"),
    );
    let (outcome, refused) = drive(open, {
        let gate = gate.clone();
        move |suspender| {
            gate.wait_entered(1);
            let answer = suspend_retrying(&suspender);
            gate.release();
            answer
        }
    });
    let error = refused.expect_err("an open stream refuses the suspend");
    assert!(
        error.message.contains("active resource"),
        "{}",
        error.message
    );
    assert!(matches!(outcome, RunOutcome::Done(_)), "{outcome:?}");

    let gate = Gate::default();
    let rt = with_gates(bench.runtime(), &[("", gate.clone())]);
    let closed = rt.program(
        "const cs = new CompressionStream('gzip')
        const writer = cs.writable.getWriter()
        await writer.close()
        mark()
        for (;;) {}
        return 'unreachable'",
        &ProgramOptions::new().run_id("compress-closed"),
    );
    let (outcome, answer) = drive(closed, {
        let gate = gate.clone();
        move |suspender| {
            gate.wait_entered(1);
            let answer = suspend_retrying(&suspender);
            gate.release();
            answer
        }
    });
    assert!(
        matches!(answer, Ok(RunOutcome::Suspended(_))),
        "a closed stream suspends: {answer:?}"
    );
    assert!(matches!(outcome, RunOutcome::Suspended(_)), "{outcome:?}");
}

#[cfg(feature = "fetch")]
#[test]
fn suspend_guard_blocks_open_fetch_response_and_inflight_request() {
    // A body the server sends in two halves: the head and the first bytes now, the rest when the test says so.
    let body = Gate::default();
    let hold = Gate::default();
    let (paused, holding) = (body.clone(), hold.clone());
    let (base, _log) = serve_with(move |seen, stream| {
        if seen.path == "/paused" {
            stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\n01234",
            )?;
            stream.flush()?;
            paused.wait_released();
            stream.write_all(b"56789")?;
            stream.flush()
        } else {
            // No headers at all: the request is in flight until the client aborts it.
            holding.wait_released();
            Ok(())
        }
    });
    let bindings = json!({ "base": base });

    // A session that opens a response and leaves its body live.
    let bench = bench(&[]);
    let runtime = bench.runtime();
    let (mut session, started) = runtime.session(
        r#"
        let res = null
        return {
          start: async () => { res = await fetch(base + '/paused') },
          drain: async () => await res.text(),
          cancel: async () => { await res.body.cancel() },
          drop: () => { res = null },
        }
        "#,
        &ProgramOptions::new().bindings(bindings.as_object().unwrap().clone()),
    );
    assert_ok(&started);
    fn live(session: &psychoscript::Session, what: &str) {
        let error = session.save().expect_err(what);
        assert!(
            error.message.contains("still live"),
            "{what}: {}",
            error.message
        );
    }

    assert_ok(&session.call("start", &[]));
    live(&session, "an undrained body blocks the save");
    body.release();
    assert_eq!(json_of(&session.call("drain", &[])), json!("0123456789"));
    session.save().expect("a drained body saves");

    assert_ok(&session.call("start", &[]));
    live(&session, "an unread body blocks the save");
    assert_ok(&session.call("cancel", &[]));
    session.save().expect("a cancelled body saves");

    assert_ok(&session.call("start", &[]));
    live(&session, "a body the program still holds blocks the save");
    assert_ok(&session.call("drop", &[]));
    session.save().expect("a dropped body saves");

    // A resumable program: a live body refuses the suspend, and a drained one allows it.
    let gate = Gate::default();
    let rt = with_gates(bench.runtime(), &[("", gate.clone())]);
    let open = rt.program(
        "const res = await fetch(base + '/paused')\nmark()\nwhile (held()) {}\nreturn 'done'",
        &ProgramOptions::new()
            .run_id("fetch-live")
            .bindings(bindings.as_object().unwrap().clone()),
    );
    let (outcome, refused) = drive(open, {
        let gate = gate.clone();
        move |suspender| {
            gate.wait_entered(1);
            let answer = suspend_retrying(&suspender);
            gate.release();
            answer
        }
    });
    let error = refused.expect_err("a live body refuses the suspend");
    assert!(error.message.contains("still live"), "{}", error.message);
    assert!(matches!(outcome, RunOutcome::Done(_)), "{outcome:?}");

    let gate = Gate::default();
    let rt = with_gates(bench.runtime(), &[("", gate.clone())]);
    let drained = rt.program(
        "const res = await fetch(base + '/paused')\nawait res.text()\nmark()\nfor (;;) {}\nreturn 'unreachable'",
        &ProgramOptions::new()
            .run_id("fetch-drained")
            .bindings(bindings.as_object().unwrap().clone()),
    );
    let (outcome, answer) = drive(drained, {
        let gate = gate.clone();
        move |suspender| {
            gate.wait_entered(1);
            let answer = suspend_retrying(&suspender);
            gate.release();
            answer
        }
    });
    assert!(
        matches!(answer, Ok(RunOutcome::Suspended(_))),
        "a drained body suspends: {answer:?}"
    );
    assert!(matches!(outcome, RunOutcome::Suspended(_)), "{outcome:?}");

    // And before the head arrives, the request itself is in flight: refused, then allowed once aborted.
    let first = Gate::default();
    let second = Gate::default();
    let rt = with_gates(
        bench.runtime(),
        &[("", first.clone()), ("2", second.clone())],
    );
    let program = rt.program(
        "const controller = new AbortController()
        const pending = fetch(base + '/hold', { signal: controller.signal })
        pending.catch(() => {})
        mark()
        while (held()) {}
        controller.abort()
        try { await pending } catch (error) {}
        mark2()
        for (;;) {}
        return 'unreachable'",
        &ProgramOptions::new()
            .run_id("fetch-inflight")
            .bindings(bindings.as_object().unwrap().clone()),
    );
    let (outcome, answers) = drive(program, move |suspender| {
        first.wait_entered(1);
        let refused = suspend_retrying(&suspender);
        first.release();
        second.wait_entered(1);
        let allowed = suspend_retrying(&suspender);
        second.release();
        (refused, allowed)
    });
    assert!(
        answers.0.is_err(),
        "an in-flight request refuses the suspend: {:?}",
        answers.0
    );
    assert!(
        matches!(answers.1, Ok(RunOutcome::Suspended(_))),
        "an aborted request suspends: {:?}",
        answers.1
    );
    assert!(matches!(outcome, RunOutcome::Suspended(_)), "{outcome:?}");
    hold.release();
}

// ---- what a scope keeps a run away from --------------------------------------------------------------------------

#[test]
fn fs_scope_roots_blocks_escapes_and_masks_mode() {
    let bench = bench(&[]);
    let allowed = bench.dir.join("allowed");
    let outside = bench.dir.join("outside");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), b"the secret").unwrap();

    let host = Host::new(&allowed).with_fs_scope(FsScope::roots([&allowed]));
    let std = Std::new(host).unwrap();
    let runtime = runtime_of(&std);
    let bindings = json!({ "outside": outside.to_string_lossy() });

    let got = json_of(&runtime.execute_with(
        r#"
        const attempt = async (work) => { try { await work(); return 'ok' } catch (error) { return error.code ?? error.name } }
        const inside = await fs.write('inside.txt', 'hello').then(() => fs.read('inside.txt', 'utf8'))
        await fs.write('mode.txt', 'x', { mode: 0o4755 })
        const mode = (await fs.stat('mode.txt')).mode
        return [
          inside,
          mode & 0o777,
          mode & 0o7000,
          await attempt(() => fs.read('../outside/secret.txt')),
          await attempt(() => fs.write('../outside/other.txt', 'x')),
          await attempt(() => fs.list('../outside')),
          await attempt(() => fs.stat('../outside/secret.txt')),
          await attempt(() => fs.remove('../outside/secret.txt')),
          await attempt(() => fs.read(outside + '/secret.txt')),
          'done',
        ]
        "#,
        &ProgramOptions::new().bindings(bindings.as_object().unwrap().clone()),
    ));
    assert_eq!(
        got,
        json!([
            "hello", 0o755, 0, "EACCES", "EACCES", "EACCES", "EACCES", "EACCES", "EACCES", "done"
        ])
    );

    // A link inside the root that leads out of it is followed by the scope and refused.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(outside.join("secret.txt"), allowed.join("secret-link")).unwrap();
        symlink(&outside, allowed.join("door")).unwrap();
        let got = json_of(&runtime.execute_with(
            r#"
            const attempt = async (work) => { try { await work(); return 'ok' } catch (error) { return error.code ?? error.name } }
            return [
              await attempt(() => fs.read('secret-link')),
              await attempt(() => fs.stat('secret-link')),
              await attempt(() => fs.write('door/new.txt', 'x')),
              await attempt(() => fs.list('door')),
              await attempt(() => process.exec(['sh', '-c', 'true'], { cwd: '../outside' })),
            ]
            "#,
            &ProgramOptions::new(),
        ));
        assert_eq!(
            got,
            json!(["EACCES", "EACCES", "EACCES", "EACCES", "EACCES"])
        );
    }
}

#[cfg(feature = "fetch")]
#[test]
fn http_scope_blocks_private_ips_disallowed_hosts_and_unsafe_redirects() {
    let (base_a, log_a) = serve(|_| Reply::text(200, "ok"));

    let scoped = |scope: HttpScope| {
        let std = Std::new(Host::new(".").with_http_scope(scope)).unwrap();
        runtime_of(&std)
    };
    let refused = |runtime: &Runtime, url: String, what: &str| {
        let outcome = runtime.execute_with(
            "try { const res = await fetch(url); return ['ok', res.status] } catch (error) { return [error.name, error.message] }",
            &ProgramOptions::new().bindings(json!({ "url": url }).as_object().unwrap().clone()),
        );
        let got = json_of(&outcome);
        assert_eq!(got[0], "TypeError", "{what}: {got}");
        got[1].as_str().unwrap().to_owned()
    };

    // The default scope refuses the machine's own addresses before a byte is sent.
    let message = refused(
        &scoped(HttpScope::scoped()),
        format!("{base_a}/"),
        "a private address",
    );
    assert!(message.contains("private or reserved"), "{message}");
    assert!(log_a.lock().unwrap().is_empty(), "the server saw a request");

    // A host list is the other half of the scope: an address that isn't named is refused too.
    let message = refused(
        &scoped(
            HttpScope::scoped()
                .deny_private_ips(false)
                .allow_host("example.com"),
        ),
        format!("{base_a}/"),
        "a host that isn't allowed",
    );
    assert!(
        message.contains("not one of the run's allowed hosts"),
        "{message}"
    );
    assert!(log_a.lock().unwrap().is_empty(), "the server saw a request");

    // Named, and with private addresses admitted, the request goes through.
    let allowed = scoped(
        HttpScope::scoped()
            .deny_private_ips(false)
            .allow_host("127.0.0.1"),
    );
    let got = json_of(&allowed.execute_with(
        "const res = await fetch(url + '/ok'); return [res.status, await res.text()]",
        &ProgramOptions::new().bindings(json!({ "url": base_a }).as_object().unwrap().clone()),
    ));
    assert_eq!(got, json!([200, "ok"]));
    assert_eq!(log_a.lock().unwrap().len(), 1);

    // A redirect is a hop of its own: the first is inside the scope, and the second is not.
    let (base_b, log_b) = serve(|_| Reply::text(200, "secret"));
    let port_b = base_b.strip_prefix("http://127.0.0.1:").unwrap().to_owned();
    let (redirects, log_redirects) = serve(move |_| Reply {
        status: 302,
        headers: vec![(
            "location".to_owned(),
            format!("http://localhost:{port_b}/secret"),
        )],
        body: vec![Vec::new()],
    });
    let message = refused(
        &scoped(
            HttpScope::scoped()
                .deny_private_ips(false)
                .allow_host("127.0.0.1"),
        ),
        format!("{redirects}/start"),
        "a redirect out of the scope",
    );
    assert!(
        message.contains("not one of the run's allowed hosts"),
        "{message}"
    );
    assert_eq!(
        log_redirects.lock().unwrap().len(),
        1,
        "the first hop was sent"
    );
    assert!(
        log_b.lock().unwrap().is_empty(),
        "the redirect reached the second server"
    );
}
