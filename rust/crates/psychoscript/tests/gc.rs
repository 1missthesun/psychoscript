//! What the collector must keep that the conformance cases do not reach.

use psychoscript::Runtime;

/// A closure only the heap holds swaps the value out of its cell while a cycle marks, so the cell no longer refers to
/// it when the collector gets there: the value it returned must survive anyway. Cycles overlap the swap reliably only
/// with `PSYCHOSCRIPT_GC_STRESS=1`. The padding closure keeps `x` off cell 0, which any zero on the stack keeps.
#[test]
fn a_value_swapped_out_of_a_cell_survives_the_cycle() {
    let code = r#"
        function make() {
          let pad = 0
          const g = () => pad
          let x = { v: g() }
          return (y) => {
            const old = x
            x = y
            return old
          }
        }
        const holder = { f: make() }
        let bad = 0
        for (let i = 1; i < 2000; i++) {
          const old = holder.f({ v: i })
          for (let j = 0; j < 300; j++) [j, { j }]
          if (old.v !== i - 1) bad++
        }
        return bad
    "#;
    let outcome = Runtime::make().execute(code);
    assert_eq!(outcome.json().unwrap(), serde_json::json!(0));
}

/// Map keys and property names made and dropped all the time: their atoms are freed and their ids reused, so the
/// atom table stays near what is live (about 2,000 keys) instead of growing by one per key ever used (about 200,000
/// here). The run stops for the host every round, where it reports its heap.
#[cfg(feature = "gc-stats")]
#[test]
fn atoms_of_dropped_keys_are_freed() {
    use std::sync::{Arc, Mutex};

    use psychoscript::{HostFunction, HostValue};

    let code = r#"
        const m = new Map()
        let n = 0
        for (let round = 0; round < 200; round++) {
          for (let j = 0; j < 500; j++, n++) {
            m.set("key" + n, n)
            if (n >= 1000) m.delete("key" + (n - 1000))
            const o = { [`dyn${n}`]: n }
            o[`dyn${n + 1}`] = n
            delete o[`dyn${n}`]
          }
          await tick()
        }
        let sum = 0
        for (const [k, v] of m) if (k === "key" + v) sum += 1
        return [m.size, sum, m.get("key" + (n - 1))]
    "#;
    let peak = Arc::new(Mutex::new(0u64));
    let seen = peak.clone();
    let rt = Runtime::make().globals(move |run| {
        let (run, seen) = (run.clone(), seen.clone());
        [(
            "tick",
            HostFunction::new_async(move |_, _| {
                let atoms = run.heap_stats().atoms;
                let mut p = seen.lock().unwrap();
                *p = (*p).max(atoms);
                async { Ok(HostValue::Undefined) }
            }),
        )]
    });
    let outcome = rt.execute(code);
    assert_eq!(
        outcome.json().unwrap(),
        serde_json::json!([1000, 1000, 99999])
    );
    let peak = *peak.lock().unwrap();
    assert!(peak > 0 && peak < 40_000, "{peak} atoms at most");
}

/// `JSON.stringify` keeps an object's keys while a replacer runs, and the replacer may delete the properties and
/// allocate enough for cycles to run: the keys still left to write, held by nothing but the walk, must keep their
/// atoms, or they would print under another key's name. Cycles overlap the walk reliably only with
/// `PSYCHOSCRIPT_GC_STRESS=1`.
#[test]
fn keys_only_json_stringify_holds_survive() {
    let code = r#"
        function churn() {
          const a = []
          for (let i = 0; i < 200; i++) a.push({ i })
          return a.length
        }
        let bad = 0
        for (let r = 0; r < 40; r++) {
          const o = {}
          for (let k = 0; k < 10; k++) o["p" + r + "_" + k] = k
          const first = "p" + r + "_0"
          const got = JSON.stringify(o, function (key, v) {
            churn()
            if (key === first) for (const k of Object.keys(this)) if (k !== first) delete this[k]
            return v === undefined ? "gone" : v
          })
          let want = '{"' + first + '":0'
          for (let k = 1; k < 10; k++) want += ',"p' + r + "_" + k + '":"gone"'
          if (got !== want + "}") bad++
        }
        return bad
    "#;
    let outcome = Runtime::make().execute(code);
    assert_eq!(outcome.json().unwrap(), serde_json::json!(0));
}

/// Accessor halves only an accessor holds: a getter and setter defined and replaced on a long-lived object while cycles
/// run (a write of a pair into an object already traced must reach the collector), and an accessor's pair copied by
/// `defineProperty` from a descriptor that is then dropped. Cycles overlap the writes reliably only with
/// `PSYCHOSCRIPT_GC_STRESS=1`.
#[test]
fn accessor_halves_survive_the_cycle() {
    let code = r#"
        const holder = { n: 0 }
        let bad = 0
        for (let i = 1; i < 1500; i++) {
          const v = { i }
          Object.defineProperty(holder, "x", { get() { return v }, set(w) { v.i = w }, configurable: true })
          const lit = { get y() { return [i] } }
          holder.lit = lit
          for (let j = 0; j < 200; j++) [j, { j }]
          holder.x = holder.x.i + 1
          if (holder.x.i !== i + 1 || holder.lit.y[0] !== i) bad++
        }
        return bad
    "#;
    let outcome = Runtime::make().execute(code);
    assert_eq!(outcome.json().unwrap(), serde_json::json!(0));
}

/// Chained ephemerons (`rootKey -> k2 -> [wm2, k3] -> { secret: 42 }`) and `WeakSet` memberships survive across
/// many GC cycles (runs in default builds without `gc-stats`).
#[test]
fn weak_map_and_weak_set_chained_ephemerons_survive() {
    let code = r#"
        const wm = new WeakMap()
        const ws = new WeakSet()
        const rootKey = { id: "root" }
        {
          const k2 = { id: "mid" }
          const k3 = { id: "leaf" }
          const wm2 = new WeakMap()
          wm2.set(k3, { secret: 42 })
          wm.set(k2, [wm2, k3])
          wm.set(rootKey, k2)
          ws.add(rootKey)
          ws.add(k2)
        }
        for (let round = 0; round < 60; round++) {
          for (let j = 0; j < 1500; j++) {
            const k = { round, j }
            wm.set(k, { back: k, data: [round, j] })
            ws.add(k)
          }
        }
        const mid = wm.get(rootKey)
        const pair = wm.get(mid)
        return [
          wm.has(rootKey),
          mid.id,
          ws.has(rootKey),
          ws.has(mid),
          pair[1].id,
          pair[0].get(pair[1]).secret,
        ]
    "#;
    let outcome = Runtime::make().execute(code);
    assert_eq!(
        outcome.json().unwrap(),
        serde_json::json!([true, "mid", true, true, "leaf", 42])
    );
}

/// `WeakMap` and `WeakSet` collect entries whose keys become unreachable (including values that reference their own
/// key), keeping peak live objects bounded well below total allocations.
#[cfg(feature = "gc-stats")]
#[test]
fn weak_map_and_weak_set_collect_dead_entries() {
    use std::sync::{Arc, Mutex};

    use psychoscript::{HostFunction, HostValue};

    let code = r#"
        const wm = new WeakMap()
        const ws = new WeakSet()
        const live = { id: "keep" }
        wm.set(live, { ok: true })
        ws.add(live)
        for (let round = 0; round < 150; round++) {
          for (let j = 0; j < 1000; j++) {
            const k = { round, j }
            wm.set(k, { back: k, data: [round, j] })
            ws.add(k)
          }
          await tick()
        }
        return [wm.get(live).ok, ws.has(live)]
    "#;
    let peak = Arc::new(Mutex::new(0u64));
    let seen = peak.clone();
    let rt = Runtime::make().globals(move |run| {
        let (run, seen) = (run.clone(), seen.clone());
        [(
            "tick",
            HostFunction::new_async(move |_, _| {
                let objects = run.heap_stats().objects;
                let mut p = seen.lock().unwrap();
                *p = (*p).max(objects);
                async { Ok(HostValue::Undefined) }
            }),
        )]
    });
    let outcome = rt.execute(code);
    assert_eq!(outcome.json().unwrap(), serde_json::json!([true, true]));
    let peak = *peak.lock().unwrap();
    // 150 rounds * 1000 * 3 = 450,000 objects allocated; ephemeron GC keeps live objects well below that.
    assert!(peak > 0 && peak < 100_000, "peak live objects was {peak}");
}

/// A 20,000-entry reverse-ordered `WeakMap` chain resolves in O(N + E) linear time during both GC and
/// `max_heap_bytes` measurement without stalling past `timeout_ms`.
#[test]
fn reverse_ordered_weak_map_chain_is_linear_time() {
    use psychoscript::Limits;

    let code = r#"
        const N = 20000
        const wm = new WeakMap()
        let root
        {
          const keys = []
          for (let i = 0; i < N; i++) keys.push({ i })
          // Insert in reverse order so a naive rescan fixpoint would take O(N^2).
          for (let i = N - 1; i > 0; i--) wm.set(keys[i - 1], keys[i])
          wm.set(keys[N - 1], { done: N })
          root = keys[0]
        }
        // Trigger GC cycles and heap measurements while the 20k reverse chain is live.
        for (let j = 0; j < 40000; j++) {
          const dead = { j }
          wm.set(dead, [j])
        }
        let cur = root
        let steps = 0
        while (wm.has(cur)) {
          cur = wm.get(cur)
          steps++
        }
        return [steps, cur.done]
    "#;
    let rt = Runtime::make().limits(Limits {
        timeout_ms: Some(5_000),
        max_heap_bytes: Some(64 * 1024 * 1024),
        ..Limits::default()
    });
    let outcome = rt.execute(code);
    assert_eq!(outcome.json().unwrap(), serde_json::json!([20000, 20000]));
}

/// An object or string value read from a `WeakMap`, then deleted from it and stored on an already-black object during
/// marking must survive the cycle (Yuasa SATB read barrier on `WeakMap.prototype.get`).
#[test]
fn weak_map_value_read_and_deleted_during_marking_survives() {
    let code = r#"
        const wm = new WeakMap()
        const holder = { saved: null, text: "" }
        let bad = 0
        for (let i = 1; i <= 1500; i++) {
          const k1 = { k: i }
          const k2 = { k: -i }
          wm.set(k1, { i })
          wm.set(k2, "val_" + i + "_" + (i * 7))
          for (let j = 0; j < 150; j++) [j, { j }]
          const v = wm.get(k1)
          const s = wm.get(k2)
          wm.delete(k1)
          wm.delete(k2)
          holder.saved = v
          holder.text = s
          for (let j = 0; j < 150; j++) [j, { j }]
          if (holder.saved.i !== i) bad++
          if (holder.text !== "val_" + i + "_" + (i * 7)) bad++
        }
        return bad
    "#;
    let outcome = Runtime::make().execute(code);
    assert_eq!(outcome.json().unwrap(), serde_json::json!(0));
}

/// `WeakMap` and `WeakSet` allocated while a cycle is marking or sweeping weak tables keep live entries and drop
/// dead ones cleanly (exercises `gc_register_weak` and `Phase::SweepWeak` under `PSYCHOSCRIPT_GC_STRESS=1`).
#[test]
fn weak_tables_allocated_during_marking_stay_consistent() {
    let code = r#"
        const kept = []
        let bad = 0
        for (let i = 0; i < 600; i++) {
          const wm = new WeakMap()
          const ws = new WeakSet()
          const k = { i }
          wm.set(k, { v: i })
          wm.set({ dead: i }, { deadVal: i })
          ws.add(k)
          ws.add({ dead: i })
          if (i % 10 === 0) kept.push([wm, ws, k, i])
          for (let j = 0; j < 120; j++) [j, { j }]
        }
        for (const [wm, ws, k, i] of kept) {
          if (!ws.has(k) || wm.get(k).v !== i) bad++
        }
        return [kept.length, bad]
    "#;
    let outcome = Runtime::make().execute(code);
    assert_eq!(outcome.json().unwrap(), serde_json::json!([60, 0]));
}

/// Long-lived string churn across many GC cycles reuses freed string slots and stays bounded.
#[cfg(feature = "gc-stats")]
#[test]
fn transient_string_churn_reuses_slots_and_stays_bounded() {
    use std::sync::{Arc, Mutex};

    use psychoscript::{HostFunction, HostValue};

    let code = r#"
        let last = ""
        for (let round = 0; round < 100; round++) {
          for (let j = 0; j < 4000; j++) {
            last = "str_" + round + "_" + j
          }
          await tick()
        }
        return last
    "#;
    let peak = Arc::new(Mutex::new(0u64));
    let seen = peak.clone();
    let rt = Runtime::make().globals(move |run| {
        let (run, seen) = (run.clone(), seen.clone());
        [(
            "tick",
            HostFunction::new_async(move |_, _| {
                let strings = run.heap_stats().strings;
                let mut p = seen.lock().unwrap();
                *p = (*p).max(strings);
                async { Ok(HostValue::Undefined) }
            }),
        )]
    });
    let outcome = rt.execute(code);
    assert_eq!(outcome.json().unwrap(), serde_json::json!("str_99_3999"));
    let peak = *peak.lock().unwrap();
    // 400,000+ transient strings allocated; collection keeps live strings far below total allocations.
    assert!(peak > 0 && peak < 100_000, "peak live strings was {peak}");
}
