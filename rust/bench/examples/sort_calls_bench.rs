//! Benchmark for comparator sort returns and inline ASCII string comparisons.

use std::time::Duration;

use psychoscript::thread_clock::ThreadClock;
use psychoscript::{Clock, Limits, Runtime};

const SORT_10K: &str = "const a = []; for (let i = 0; i < 10000; i++) a.push({ id: 'ses_' + ((i * 7919) % 10000) }); a.sort((x, y) => x.id < y.id ? -1 : x.id > y.id ? 1 : 0); return a.length";

fn main() {
    let rt = Runtime::make().limits(Limits {
        slice_ms: Some(10_000),
        max_heap_bytes: Some(128 << 20),
        clock: Clock::ThreadCpu,
        ..Limits::default()
    });
    let compiled = rt.compile(SORT_10K).unwrap();
    assert!(rt.execute(&compiled).result.is_ok());
    let clk = ThreadClock::current();
    let mut samples: Vec<Duration> = (0..5)
        .map(|_| {
            let start = clk.now();
            assert!(rt.execute(&compiled).result.is_ok());
            clk.now().saturating_sub(start)
        })
        .collect();
    samples.sort();
    println!(
        "{:<24} {:>10.2} ms",
        "sort-10k-str",
        samples[2].as_secs_f64() * 1e3
    );
}
