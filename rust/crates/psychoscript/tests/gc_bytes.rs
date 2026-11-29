//! What a run holds stays near its heap cap, whether it makes large garbage or keeps what it makes. The collector
//! paces itself by slots, and the heap was measured at the safe points the fuel brings: a few large arrays, strings
//! or byte arrays are few slots and few steps, however many bytes they are.
//!
//! The process's allocator counts for this file's one test, so it has the binary to itself.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use psychoscript::{DiagnosticKind, Limits, Outcome, Runtime};

static HELD: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct Counting;

fn took(bytes: usize) {
    let held = HELD.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(held, Ordering::Relaxed);
}

// SAFETY: every call goes to the system allocator unchanged; the counters only observe.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        took(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        took(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        HELD.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        HELD.fetch_sub(layout.size(), Ordering::Relaxed);
        took(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const CAP: usize = 32 << 20;

/// Runs `code` under the cap: how it ended, and the most it held at once.
fn held_by(code: &str) -> (Outcome, usize) {
    let rt = Runtime::make().limits(Limits {
        max_heap_bytes: Some(CAP as u64),
        ..Limits::default()
    });
    let before = HELD.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let outcome = rt.execute(code);
    (outcome, PEAK.load(Ordering::Relaxed) - before)
}

/// Under a cap of 32 MiB each of these programs holds no more than three times the cap.
///
/// Each of the first loops makes garbage by the megabyte a time round (8 MiB, or 2 to 3 MiB from the object) and keeps
/// none of it, 160 to 320 MiB in all: the run ends. Without a collection asked for by the bytes allocated, each held
/// all it made. Each of the next keeps what it makes: it is stopped at its cap when it passes it, not at the safe
/// point its fuel brings, a hundred allocations and 800 MiB on. The last make their garbage where no loop of the
/// program's turns, in a callback a built-in calls or in a recursion, 480 MiB or more in all, and keep a little a
/// round, which the result shows the collections kept: without a safe point between frames each held all it made.
/// The last are statements in a row, with no loop, call or return between them, where nothing measured the heap or
/// collected: the ones that keep nothing end, and the one that keeps its arrays is stopped at its cap, where it
/// held all 320 MiB until its body returned. One of them keeps 27 MB of the 32 MiB while it makes garbage past the
/// cap: it ends too, since a measurement counts what the run can reach and garbage never fails a run.
#[test]
fn a_run_holds_no_more_than_three_times_its_heap_cap() {
    let array = "const a = Array(500000).fill(1)";
    let object = "const o = {}; for (let k = 0; k < 100000; k++) o['k' + k] = k";
    for (setup, body, rounds) in [
        ("", "new Uint8Array(8 << 20)", 40),
        ("const s = 'x'.repeat(4 << 20)", "s + i", 40),
        (array, "a.slice()", 40),
        (array, "const [x, ...rest] = a", 40),
        (array, "g.apply(null, a)", 40),
        (object, "for (const k in o) break", 100),
        (object, "const { k0, ...rest } = o", 100),
        (object, "structuredClone(o)", 100),
    ] {
        let (outcome, held) = held_by(&format!(
            "function g() {{ return arguments.length }}\n{setup}\nfor (let i = 0; i < {rounds}; i++) {{ {body} }}\nreturn 1"
        ));
        assert_eq!(outcome.json().unwrap(), serde_json::json!(1), "{body}");
        assert!(held < 3 * CAP, "{body}: held {} MiB", held >> 20);
    }
    for body in [
        "keep.push(new Uint8Array(8 << 20))",
        "keep.push('x'.repeat(4 << 20) + i)",
        "keep.push(a.slice())",
    ] {
        let (outcome, held) = held_by(&format!(
            "{array}\nconst keep = []\nfor (let i = 0; ; i++) {{ {body} }}"
        ));
        assert_eq!(
            outcome.result.unwrap_err().kind,
            DiagnosticKind::MemoryLimitExceeded,
            "{body}"
        );
        assert!(held < 3 * CAP, "{body}: held {} MiB", held >> 20);
    }
    let setup =
        "const each = Array(60).fill(0); const sum = (a) => a.reduce((n, x) => n + x[0], 0)";
    for body in [
        "let n = 0; each.forEach((_, i) => { G; n += i }); return n",
        "return sum(each.map((_, i) => { G; return [i] }))",
        "return sum(Array.from({ length: 60 }, (_, i) => { G; return [i] }))",
        "return sum(each.map((_, i) => [i]).sort((a, b) => { G; return b[0] - a[0] }))",
        "let n = 0; 'x'.repeat(60).replace(/x/g, (_, i) => { G; n += i; return '' }); return n",
        "return sum(JSON.parse(JSON.stringify(each.map((_, i) => [i])), (k, v) => { G; return v }))",
        "function f(k) { G; return k && k + f(k - 1) } return f(59)",
    ] {
        let code = format!("{setup}\n{body}").replace("G;", "new Uint8Array(8 << 20);");
        let (outcome, held) = held_by(&code);
        assert_eq!(outcome.json().unwrap(), serde_json::json!(1770), "{body}");
        assert!(held < 3 * CAP, "{body}: held {} MiB", held >> 20);
    }
    let text = "const s = 'x'.repeat(4 << 20); let t";
    let fits = "k[0] = 0; [...a]; k[0] = Array(1200000).fill(2);";
    for (setup, statement, kept) in [
        (array, "[...a];", false),
        (array, "a.slice();", false),
        (text, "t = s + 'a';", false),
        (object, "for (const k in o) break;", false),
        (array, fits, false),
        (array, "k.push([...a]);", true),
    ] {
        let statements = format!("{statement}\n").repeat(if kept { 40 } else { 100 });
        let (outcome, held) = held_by(&format!("{setup}\nconst k = [];\n{statements}return 1"));
        match kept {
            false => assert_eq!(outcome.json().unwrap(), serde_json::json!(1), "{statement}"),
            true => assert_eq!(
                outcome.result.unwrap_err().kind,
                DiagnosticKind::MemoryLimitExceeded,
                "{statement}"
            ),
        }
        assert!(held < 3 * CAP, "{statement}: held {} MiB", held >> 20);
    }
}
