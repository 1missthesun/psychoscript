//! Benchmarks for HostValue crossing both ways (600 changed IDs in, 200 UI rows out).

use std::time::Duration;

use psychoscript::thread_clock::ThreadClock;
use psychoscript::{Call, Clock, HostFunction, HostValue, Limits, Runtime};

const HELPERS: &str = r#"
const plugin = {
  span(text, style) { return style ? { text, ...style } : { text } },
  text(content, props) {
    const spans = typeof content === "string" ? [{ text: content }] : content
    return props ? { type: "text", spans, ...props } : { type: "text", spans }
  },
  column(children, props) { return props ? { type: "box", row: false, children, ...props } : { type: "box", row: false, children } },
  show(node) { return { type: "show", node } },
}
function rows(n) {
  const out = []
  for (let i = 1; i <= n; i++) out.push(plugin.text([plugin.span("row ", { fg: "text.muted" }), plugin.span(String(i), { bold: true })]))
  return plugin.show(plugin.column(out))
}
"#;

fn limits() -> Limits {
    Limits {
        slice_ms: Some(1_000),
        max_heap_bytes: Some(32 << 20),
        clock: Clock::ThreadCpu,
        ..Limits::default()
    }
}

fn measure(runs: usize, mut f: impl FnMut()) -> Duration {
    f();
    let clk = ThreadClock::current();
    let mut samples: Vec<Duration> = (0..runs)
        .map(|_| {
            let start = clk.now();
            f();
            clk.now().saturating_sub(start)
        })
        .collect();
    samples.sort();
    samples[runs / 2]
}

fn main() {
    // 1. Copy in: 600 short strings in 3 arrays across host -> VM boundary.
    let ids: Vec<HostValue> = (0..200)
        .map(|i| HostValue::from(format!("ses_{i:04}")))
        .collect();
    let changed = HostValue::object([
        ("sessions", HostValue::array(ids.clone())),
        ("lists", HostValue::array(ids.clone())),
        ("messages", HostValue::array(ids)),
    ]);
    let give = HostFunction::new(move |_, _: &Call| changed.clone());
    let sink = HostFunction::new(|args: Vec<HostValue>, _: &Call| {
        std::hint::black_box(&args);
        HostValue::Undefined
    });
    let rt = Runtime::make()
        .globals(move |_| {
            [
                ("give", HostValue::from(give.clone())),
                ("sink", HostValue::from(sink.clone())),
            ]
        })
        .limits(limits());

    let c_in = rt
        .compile("let n = 0; for (let k = 0; k < 200; k++) { const c = give(); n += c.sessions.length + c.lists.length + c.messages.length } return n")
        .unwrap();
    let took_in = measure(7, || {
        assert_eq!(rt.execute(&c_in).json().unwrap().as_f64(), Some(120_000.0));
    });
    println!(
        "{:<24} {:>10.1} us/call",
        "input-heavy-600",
        took_in.as_secs_f64() * 1e6 / 200.0
    );

    // 2. Copy out: 200 UI rows across VM -> host boundary.
    let c_out = rt
        .compile(&format!(
            "{HELPERS}
const t = rows(200); for (let k = 0; k < 50; k++) sink(t); return 1"
        ))
        .unwrap();
    let took_out = measure(7, || {
        assert!(rt.execute(&c_out).result.is_ok());
    });
    println!(
        "{:<24} {:>10.1} us/render",
        "cross-200-rows",
        took_out.as_secs_f64() * 1e6 / 50.0
    );
}
