//! What the collector must keep that the conformance cases do not reach.

#![cfg(feature = "compiler")]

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

/// End-to-end post-spike reclamation + snapshot round-trip covering transient strings, dynamic
/// property atoms, closure cells, lone-surrogate (`wtf`) strings, and long `grow` buffers.
#[test]
fn transient_arena_spike_survives_gc_and_snapshot_round_trip() {
    use psychoscript::{Data, Limits, ProgramOptions, from_bytes, to_bytes};

    let code = r#"
        let counter = 10;
        const inc = () => ++counter;
        const kept = {};
        kept["kept_" + "atom"] = 42;
        const keptStr = "kept_" + "string";
        const keptWtf = "\uD800_" + "kept";
        const pad = "g".repeat(96);
        const keptGrow = pad + "_kept_" + pad;
        let hold = null;
        return {
            spike() {
                const strs = [];
                for (let i = 0; i < 20000; i++) strs.push("tmp_str_" + i);
                const obj = {};
                for (let i = 0; i < 10000; i++) obj["tmp_key_" + i] = i;
                const fns = [];
                for (let i = 0; i < 10000; i++) {
                    let v = i;
                    fns.push(() => v);
                }
                const wtfs = [];
                for (let i = 0; i < 2000; i++) wtfs.push("\uD800_" + i);
                const grows = [];
                for (let i = 0; i < 250; i++) grows.push(pad + "_" + i + "_end");
                hold = [strs, obj, fns, wtfs, grows];
                return hold.length;
            },
            release() {
                hold = null;
                // Allocate past `live + live / 2` (below `IDLE_MAX`) so `gc_idle` collects the dropped spike.
                let last = "";
                for (let i = 0; i < 45000; i++) last = "n" + i;
                return last.length;
            },
            check() {
                const fresh = "\uDC00_" + "ok";
                return [
                    inc(),
                    kept.kept_atom,
                    keptStr,
                    keptWtf.charCodeAt(0),
                    keptWtf.length,
                    keptGrow.length,
                    fresh.charCodeAt(0),
                ];
            },
        };
    "#;
    let rt = Runtime::make().limits(Limits {
        timeout_ms: Some(30_000),
        ..Limits::default()
    });
    let (mut session, started) = rt.session(code, &ProgramOptions::new());
    started.result.unwrap();
    let call = |s: &mut psychoscript::Session, name: &str| {
        s.call(name, &[] as &[Data]).result.unwrap().to_json()
    };
    assert_eq!(call(&mut session, "spike"), serde_json::json!(5));
    let peak_snap_bytes = to_bytes(&session.save().unwrap()).len();
    assert_eq!(call(&mut session, "release"), serde_json::json!(6));

    let bytes = to_bytes(&session.save().unwrap());
    // Trailing freed strings, atoms, and cells were truncated rather than serialized as empty slots.
    // Under `PSYCHOSCRIPT_GC_STRESS=1`, `gc_idle` skips the full cycle drain so only incremental steps run.
    // Under `PSYCHOSCRIPT_ROUNDTRIP=1`, mid-loop snapshot round-trips reset an idle VM and abort in-progress GC cycles.
    let stress = std::env::var_os("PSYCHOSCRIPT_GC_STRESS").is_some_and(|v| v == "1");
    let roundtrip = std::env::var_os("PSYCHOSCRIPT_ROUNDTRIP").is_some_and(|v| v == "1");
    if !roundtrip {
        let min_factor = if stress { 2 } else { 4 };
        assert!(
            bytes.len() * min_factor < peak_snap_bytes,
            "expected post-spike snapshot ({}) to shrink at least {min_factor}x below peak ({})",
            bytes.len(),
            peak_snap_bytes
        );
    }
    let restored_state = from_bytes(&bytes).unwrap();
    let mut restored = rt.restore_session(&restored_state).unwrap();

    let expected = serde_json::json!([11, 42, "kept_string", 0xD800, 6, 198, 0xDC00]);
    assert_eq!(call(&mut session, "check"), expected);
    assert_eq!(call(&mut restored, "check"), expected);
}

#[test]
fn slot_packed_arrays_arguments_maps_sets_gc_and_snapshot_roundtrip() {
    use psychoscript::{Data, Limits, ProgramOptions, from_bytes, to_bytes};

    let code = r#"
        function captureArgs() {
            return arguments;
        }
        const obj = { tag: "alive" };
        const str = "slot_" + "packed";
        const dense = [NaN, -0, obj, str, , 42];
        const sparse = [];
        sparse[0] = "head";
        sparse[10000001] = "far";
        const argsObj = captureArgs(NaN, -0, obj, str);
        delete argsObj[1];

        const map = new Map();
        map.set(-0, "neg_zero");
        map.set(NaN, "nan_val");
        map.set("a", 1);
        map.set("b", 2);
        map.set("c", 3);
        map.delete("b");
        map.set("b", 20);

        const set = new Set();
        set.add(-0);
        set.add(NaN);
        set.add("x");
        set.add("y");
        set.add("z");
        set.delete("y");
        set.add("y");

        // Live iterator mutation during for..of on both Map and Set.
        const mapWalk = [];
        for (const [k, v] of map) {
            mapWalk.push(String(k) + ":" + v);
            if (k === "a") {
                map.delete("c");
                map.set("d", 4);
            }
        }
        const setWalk = [];
        for (const v of set) {
            setWalk.push(String(v));
            if (v === "x") {
                set.delete("z");
                set.add("w");
            }
        }

        const ws = new WeakSet();
        const keptWeak = { id: 7 };
        ws.add(keptWeak);
        for (let i = 0; i < 4000; i++) {
            ws.add({ tmp: i });
        }

        return {
            churn() {
                for (let i = 0; i < 6000; i++) {
                    const a = [i, "t_" + i, { i }];
                    if (a.length !== 3) throw new Error("bad");
                }
                return true;
            },
            verify() {
                return [
                    Number.isNaN(dense[0]),
                    Object.is(dense[1], -0),
                    dense[2].tag,
                    dense[3],
                    !(4 in dense),
                    dense[5],
                    sparse.length,
                    sparse[0],
                    sparse[10000001],
                    Number.isNaN(argsObj[0]),
                    !(1 in argsObj),
                    argsObj[2].tag,
                    argsObj[3],
                    map.get(0),
                    map.get(NaN),
                    map.get("b"),
                    map.has("c"),
                    map.get("d"),
                    mapWalk.join(","),
                    set.has(0),
                    set.has(NaN),
                    set.has("y"),
                    set.has("z"),
                    set.has("w"),
                    setWalk.join(","),
                    ws.has(keptWeak),
                ];
            },
        };
    "#;

    let rt = Runtime::make().limits(Limits {
        timeout_ms: Some(30_000),
        ..Limits::default()
    });
    let (mut session, started) = rt.session(code, &ProgramOptions::new());
    started.result.unwrap();
    let call = |s: &mut psychoscript::Session, name: &str| {
        s.call(name, &[] as &[Data]).result.unwrap().to_json()
    };

    assert_eq!(call(&mut session, "churn"), serde_json::json!(true));
    let expected = serde_json::json!([
        true,
        true,
        "alive",
        "slot_packed",
        true,
        42,
        10_000_002,
        "head",
        "far",
        true,
        true,
        "alive",
        "slot_packed",
        "neg_zero",
        "nan_val",
        20,
        false,
        4,
        "0:neg_zero,NaN:nan_val,a:1,b:20,d:4",
        true,
        true,
        true,
        false,
        true,
        "0,NaN,x,y,w",
        true,
    ]);
    assert_eq!(call(&mut session, "verify"), expected);

    let bytes = to_bytes(&session.save().unwrap());
    let restored_state = from_bytes(&bytes).unwrap();
    let mut restored = rt.restore_session(&restored_state).unwrap();
    assert_eq!(call(&mut restored, "verify"), expected);
}

#[test]
fn slot_packed_containers_preserve_tokens_across_gc() {
    use psychoscript::{ProgramOptions, Val};

    let rt = Runtime::make();
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .expect("live session");

    let tok_a = 0x0000_1234_5678_9abc;
    let tok_b = Val::MAX_TOKEN;

    let root = session
        .enter(|ctx| {
            ctx.set_global("TOK_A", Val::token(tok_a)).unwrap();
            ctx.set_global("TOK_B", Val::token(tok_b)).unwrap();
            let api = ctx
                .eval_module(
                    r#"
                    function argsWithTokens() { return arguments; }
                    const arr = [TOK_A, , TOK_B];
                    const args = argsWithTokens(TOK_A, TOK_B);
                    const map = new Map([[TOK_A, TOK_B], [TOK_B, TOK_A]]);
                    map.delete(TOK_A);
                    map.set(TOK_A, TOK_B);
                    const set = new Set([TOK_A, TOK_B]);
                    set.delete(TOK_A);
                    set.add(TOK_A);
                    return {
                        arr,
                        args,
                        mapGetA() { return map.get(TOK_A); },
                        mapGetB() { return map.get(TOK_B); },
                        setList() { return [...set]; },
                        setHas() { return set.has(TOK_A) && set.has(TOK_B) && set.size === 2; },
                    };
                    "#,
                    "tokens.js",
                )
                .unwrap();
            ctx.root(api).unwrap()
        })
        .unwrap();

    session.collect_garbage();
    session.collect_garbage();

    session
        .enter(|ctx| {
            let api = ctx.get_root(root).unwrap();
            let arr = ctx.get(api, "arr").unwrap();
            assert_eq!(ctx.get_index(arr, 0).unwrap().as_token(), Some(tok_a));
            assert!(ctx.get_index(arr, 1).unwrap().is_undefined());
            assert_eq!(ctx.get_index(arr, 2).unwrap().as_token(), Some(tok_b));

            let args = ctx.get(api, "args").unwrap();
            assert_eq!(ctx.get_index(args, 0).unwrap().as_token(), Some(tok_a));
            assert_eq!(ctx.get_index(args, 1).unwrap().as_token(), Some(tok_b));

            let map_get_a = ctx.get(api, "mapGetA").unwrap();
            let map_get_b = ctx.get(api, "mapGetB").unwrap();
            assert_eq!(
                ctx.call(map_get_a, api, &[]).unwrap().as_token(),
                Some(tok_b)
            );
            assert_eq!(
                ctx.call(map_get_b, api, &[]).unwrap().as_token(),
                Some(tok_a)
            );

            let set_has = ctx.get(api, "setHas").unwrap();
            assert_eq!(ctx.call(set_has, api, &[]).unwrap().as_bool(), Some(true));

            let set_list = ctx.get(api, "setList").unwrap();
            let list = ctx.call(set_list, api, &[]).unwrap();
            // TOK_A was deleted and re-added, so insertion order is [TOK_B, TOK_A].
            assert_eq!(ctx.get_index(list, 0).unwrap().as_token(), Some(tok_b));
            assert_eq!(ctx.get_index(list, 1).unwrap().as_token(), Some(tok_a));
        })
        .unwrap();

    session.unroot(&[root]);
}

#[test]
fn inline1_shaped_and_dict_props_survive_gc_and_snapshot_roundtrip() {
    let code = r#"
        // 1. Inline1 objects holding dynamic string keys and nested heap references.
        const inline1List = [];
        for (let i = 0; i < 64; i++) {
            inline1List.push({ [`k_${i}`]: { val: "s_" + i } });
        }

        // 2. Shaped2, Shaped4, Shaped8, ShapedVec objects sharing hidden classes + IC hot reads/writes.
        const s2 = [];
        const s4 = [];
        const s8 = [];
        const s16 = [];
        for (let i = 0; i < 40; i++) {
            s2.push({ value: "v" + i, done: i % 2 === 0 });
            s4.push({ a: i, b: i + 1, c: "c" + i, d: { n: i } });
            s8.push({ f0: i, f1: 1, f2: 2, f3: 3, f4: 4, f5: 5, f6: 6, f7: "end" + i });
            const o16 = {};
            for (let j = 0; j < 16; j++) o16["p" + j] = i * 100 + j;
            s16.push(o16);
        }

        // 3. Delete + re-insert (Shaped -> Dict), defineProperty flag changes, and accessors.
        const mutated = { x: 1, y: 2, z: 3 };
        delete mutated.y;
        mutated.y = 20;
        Object.defineProperty(mutated, "x", { writable: false });

        let accBacking = 10;
        const withAcc = { a: 1, b: 2 };
        Object.defineProperty(withAcc, "c", {
            get() { return accBacking; },
            set(v) { accBacking = v + 1; },
            enumerable: true,
            configurable: true,
        });
        withAcc.c = 41;

        // 4. Adversarial dynamic-key objects exceeding shape caps fall back cleanly to Dict.
        const wide = {};
        for (let i = 0; i < 80; i++) wide["w_" + i] = i;

        // Churn transient garbage to force GC cycles while live objects are mutated (SATB barrier).
        for (let i = 0; i < 2000; i++) {
            const tmp = { t0: i, t1: "tmp_" + i, t2: [i] };
            tmp.t0 = i + 1;
            if (i % 10 === 0) {
                s4[i % s4.length].a += 1;
                s2[i % s2.length].value = "u" + i;
            }
        }

        return {
            verify() {
                let s4Sum = 0;
                for (let i = 0; i < s4.length; i++) s4Sum += s4[i].a + s4[i].d.n;
                return {
                    inline0: inline1List[0].k_0.val,
                    inline63: inline1List[63].k_63.val,
                    s2Done: s2[0].done,
                    s2LastVal: s2[39].value,
                    s4Sum,
                    s8Last: s8[39].f7,
                    s16Check: s16[10].p15,
                    mutatedKeys: Object.keys(mutated),
                    mutatedDescWritable: Object.getOwnPropertyDescriptor(mutated, "x").writable,
                    accVal: withAcc.c,
                    wideLen: Object.keys(wide).length,
                    wide79: wide.w_79,
                };
            }
        };
    "#;

    let rt = Runtime::make();
    let (mut session, init) = rt.session(code, &psychoscript::ProgramOptions::new());
    assert!(init.result.is_ok(), "init failed: {:?}", init.result);

    let before = session.call("verify", &[]).json().expect("verify before");
    let saved = session.save().expect("save session");
    let bytes = psychoscript::to_bytes(&saved);
    let decoded = psychoscript::from_bytes(&bytes).expect("decode snapshot");
    let mut restored = rt.restore_session(&decoded).expect("restore session");
    let after = restored.call("verify", &[]).json().expect("verify after");

    assert_eq!(before, after);
    assert_eq!(after["inline0"], serde_json::json!("s_0"));
    assert_eq!(after["inline63"], serde_json::json!("s_63"));
    assert_eq!(after["s2Done"], serde_json::json!(true));
    assert_eq!(after["s8Last"], serde_json::json!("end39"));
    assert_eq!(after["s16Check"], serde_json::json!(1015));
    assert_eq!(after["mutatedKeys"], serde_json::json!(["x", "z", "y"]));
    assert_eq!(after["mutatedDescWritable"], serde_json::json!(false));
    assert_eq!(after["accVal"], serde_json::json!(42));
    assert_eq!(after["wideLen"], serde_json::json!(80));
    assert_eq!(after["wide79"], serde_json::json!(79));
}
