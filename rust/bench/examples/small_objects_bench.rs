//! Benchmarks for small object property reads, literal fields, and spreads.

use std::time::Duration;

use psychoscript::thread_clock::ThreadClock;
use psychoscript::{Clock, Limits, Runtime};

const BUILD_ROWS: &str = r#"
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
let n = 0; for (let k = 0; k < 50; k++) n += rows(200).node.children.length; return n
"#;

const SORT_10K: &str = "const a = []; for (let i = 0; i < 10000; i++) a.push({ id: 'ses_' + ((i * 7919) % 10000) }); a.sort((x, y) => x.id < y.id ? -1 : x.id > y.id ? 1 : 0); return a.length";

fn bench(rt: &Runtime, name: &str, runs: usize, scale: f64, unit: &str, source: &str) {
    let compiled = rt.compile(source).unwrap();
    assert!(rt.execute(&compiled).result.is_ok(), "{name} failed");
    let clk = ThreadClock::current();
    let mut samples: Vec<Duration> = (0..runs)
        .map(|_| {
            let start = clk.now();
            assert!(rt.execute(&compiled).result.is_ok());
            clk.now().saturating_sub(start)
        })
        .collect();
    samples.sort();
    println!(
        "{name:<24} {:>10.2} {unit}",
        samples[runs / 2].as_secs_f64() * scale
    );
}

fn main() {
    let rt = Runtime::make().limits(Limits {
        slice_ms: Some(10_000),
        max_heap_bytes: Some(128 << 20),
        clock: Clock::ThreadCpu,
        ..Limits::default()
    });
    bench(
        &rt,
        "build-200-rows",
        7,
        1e6 / 50.0,
        "us/render",
        BUILD_ROWS,
    );
    bench(&rt, "sort-10k-str", 5, 1e3, "ms", SORT_10K);
}
